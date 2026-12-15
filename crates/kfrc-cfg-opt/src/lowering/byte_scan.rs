//! Replace a bounded search for the first nonzero byte of a nonzero
//! local word. On a little-endian target the index is cttz(word) / 8.
//! The word store stays in place for any other observers.
use super::range_table::{literal, op};
use kfrc_body::{BinaryOp, BitCountKind, CastKind, IntegerIntrinsic, TypeShape};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    ir::{
        BlockId, Function, InstRec, Opcode, Terminator, ValueFact, ValueId, decode_binop,
        decode_cast,
    },
};

fn ptr_base(f: &Function, mut v: ValueId) -> Option<ValueId> {
    for _ in 0..6 {
        let r = f.inst(v);
        if r.is_pinned() || r.is_dead() || f.scalar_int_info(f.ty(v))?.0 != 64 {
            return None;
        }
        if r.op != Opcode::Cast || decode_cast(r.aux) != CastKind::PtrToPtr {
            return Some(v);
        }
        v = ValueId(r.a);
    }
    None
}

fn word(f: &Function, v: ValueId) -> bool {
    matches!(f.types.shape(f.ty(v)),TypeShape::Int{signed:false,width} if width.bits(64)==64)
}

fn nonzero_arm(f: &Function, guard: BlockId, pre: BlockId, value: ValueId) -> bool {
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = f.blocks[guard.index()].term
    else {
        return false;
    };
    if then_target.block == else_target.block {
        return false;
    }
    let cmp = f.inst(cond);
    if cmp.op != Opcode::BinOp
        || cmp.is_dead()
        || cmp.is_pinned()
        || ValueId(cmp.a) != value
        || !word(f, ValueId(cmp.b))
        || literal(f, ValueId(cmp.b)) != Some(0)
    {
        return false;
    }
    match decode_binop(cmp.aux) {
        BinaryOp::Eq => else_target.block == pre,
        BinaryOp::Ne => then_target.block == pre,
        _ => false,
    }
}

// Skip only full-width copies introduced by a former join.
fn source(f: &Function, v: ValueId) -> Option<ValueId> {
    let r = f.inst(v);
    if f.scalar_int_info(f.ty(v))?.0 != 64 {
        return None;
    }
    let src = if r.op == Opcode::Copy {
        ValueId(r.a)
    } else {
        v
    };
    (f.scalar_int_info(f.ty(src))?.0 == 64).then_some(src)
}

// A header test for the end followed by a pure byte test and
// synchronized pointer/index increments on the backedge.
struct Search {
    head: BlockId,
    body: BlockId,
    found: BlockId,
    end: ValueId,
    index: ValueId,
}

fn search(f: &Function, head: BlockId) -> Option<Search> {
    let h = &f.blocks[head.index()];
    let &[cursor, index] = h.params.as_slice() else {
        return None;
    };
    let Terminator::Branch {
        cond,
        then_target: fail,
        else_target: step,
    } = h.term
    else {
        return None;
    };
    // Layout cleanup leaves deleted storage markers and retired
    // aggregate operations in the instruction vectors until scheduling.
    if !h
        .insts
        .iter()
        .copied()
        .filter(|&v| !f.inst(v).is_dead())
        .eq([cond])
        || !step.args.is_empty()
        || !fail.args.is_empty()
        || fail.block == step.block
        || !word(f, index)
        || !word(f, cursor)
    {
        return None;
    }
    let (lhs, limit) = op(f, cond, BinaryOp::Eq)?;
    let end = ptr_base(f, limit)?;
    if lhs != cursor || f.inst(end).op != Opcode::FieldAddr || f.inst(end).aux != 8 {
        return None;
    }
    let body = step.block;
    let b = &f.blocks[body.index()];
    let Terminator::Branch {
        cond: test,
        then_target: hit,
        else_target: back,
    } = b.term
    else {
        return None;
    };
    if !b.params.is_empty()
        || !hit.args.is_empty()
        || back.block != head
        || [body, head, fail.block].contains(&hit.block)
    {
        return None;
    }
    let &[ptr, next] = f.edge_arg_slice(back.args) else {
        return None;
    };
    let p = source(f, ptr)?;
    let q = source(f, next)?;
    let advance = f.inst(p);
    let (i, one) = op(f, q, BinaryOp::Add)?;
    if advance.op != Opcode::FieldAddr
        || advance.a != cursor.0
        || advance.aux != 1
        || i != index
        || !word(f, q)
        || !word(f, one)
        || literal(f, one)? != 1
    {
        return None;
    }
    let (v, zero) = op(f, test, BinaryOp::Ne)?;
    let load = f.inst(v);
    let allowed = [p, q, ptr, next, v, test];
    if load.op != Opcode::Load
        || load.a != cursor.0
        || load.aux != 0
        || f.scalar_int_info(f.ty(v)) != Some((8, false))
        || literal(f, zero)? != 0
        || f.ty(v) != f.ty(zero)
        || !allowed
            .iter()
            .all(|x| b.insts.contains(x) && !f.inst(*x).is_dead())
        || b.insts
            .iter()
            .any(|&x| !f.inst(x).is_dead() && (!allowed.contains(&x) || f.inst(x).is_pinned()))
    {
        return None;
    }
    Some(Search {
        head,
        body,
        found: hit.block,
        end,
        index,
    })
}

// The hit index is in 0..8. Many iterators recheck a sentinel after
// advancing their cursor, even though the guarded word was not zero.
// Preserve all work in the hit block and the selected edge arguments.
fn fold_sentinel(f: &mut Function, hit: BlockId, byte: ValueId) {
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = f.blocks[hit.index()].term
    else {
        return;
    };
    let cmp = f.inst(cond);
    if cmp.op != Opcode::BinOp || cmp.is_dead() || cmp.is_pinned() {
        return;
    }
    let limit = if cmp.a == byte.0 {
        ValueId(cmp.b)
    } else if cmp.b == byte.0 {
        ValueId(cmp.a)
    } else {
        return;
    };
    if !word(f, limit) || !matches!(literal(f, limit), Some(8..)) {
        return;
    }
    let edge = match decode_binop(cmp.aux) {
        BinaryOp::Eq => else_target,
        BinaryOp::Ne => then_target,
        _ => return,
    };
    f.set_term(hit, Terminator::Goto(edge));
}

fn replace(f: &mut Function, s: Search) -> Option<()> {
    let rpo = f.compute_rpo();
    let mut incoming = vec![Vec::new(); f.blocks.len()];
    for &bb in &rpo {
        f.blocks[bb.index()]
            .term
            .for_each_target(|t| incoming[t.block.index()].push(bb));
    }
    let &[p, q] = incoming[s.head.index()].as_slice() else {
        return None;
    };
    let pre = if p == s.body { q } else { p };
    let &[guard] = incoming[pre.index()].as_slice() else {
        return None;
    };
    if [BlockId(0), s.head, s.body].contains(&pre)
        || s.body == BlockId(0)
        || incoming[s.body.index()] != [s.head]
        || [pre, s.head, s.body, s.found].iter().any(|b| {
            let block = &f.blocks[b.index()];
            block.is_feature_guard
                || block.required_features != f.blocks[pre.index()].required_features
        })
    {
        return None;
    }
    let b = &f.blocks[pre.index()];
    let Terminator::Goto(edge) = b.term else {
        return None;
    };
    let &[start, initial] = f.edge_arg_slice(edge.args) else {
        return None;
    };
    let store = b
        .insts
        .iter()
        .rev()
        .map(|&v| f.inst(v))
        .find(|r| !r.is_dead())?;
    if store.op != Opcode::Store
        || store.aux != 0
        || !store.alias.is_local()
        || !word(f, initial)
        || literal(f, initial)? != 0
        || ptr_base(f, start)?.0 != store.a
        || ptr_base(f, ValueId(f.inst(s.end).a))?.0 != store.a
    {
        return None;
    }
    let addr = f.inst(ValueId(store.a));
    if addr.op != Opcode::SlotAddr {
        return None;
    }
    let slot = &f.slots[addr.aux as usize];
    let value = ValueId(store.b);
    if slot.size != 8
        || slot.is_indirect_ret
        || slot.alias != store.alias
        || !word(f, value)
        || !nonzero_arm(f, guard, pre, value)
    {
        return None;
    }
    // An exit could depend on the pointer, loaded byte or next index.
    // Only the current index is reproduced outside the removed loop.
    let h = &f.blocks[s.head.index()];
    let mut local = vec![h.params[0]];
    local.extend_from_slice(&h.insts);
    local.extend_from_slice(&f.blocks[s.body.index()].insts);
    let mut used = false;
    f.recompute_uses_and_visit(&rpo, |bb, v| {
        if bb != s.head && bb != s.body && local.contains(&v) {
            used = true;
        }
    });
    if used {
        return None;
    }
    let ty = f.ty(s.index);
    let code = f.add_intrinsic(IntegerIntrinsic::BitCount {
        kind: BitCountKind::TrailingZeros,
        zero_poison: true,
    });
    let (a, b) = f.push_extra(&[value.0]);
    let bits = f.append_inst(
        pre,
        InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, code, a, b),
        ty,
        ValueFact::UnsignedRange { min: 0, max: 63 },
    );
    let three = crate::reducers::emit_scalar_const(f, pre, 3, ty);
    let byte = f.append_inst(
        pre,
        InstRec::binop(BinaryOp::Shr, false, bits.0, three.0),
        ty,
        ValueFact::UnsignedRange { min: 0, max: 7 },
    );
    f.remap_all_operands(|v| if v == s.index { byte } else { v });
    fold_sentinel(f, s.found, byte);
    f.set_term(
        pre,
        Terminator::Goto(kfrc_cfg_ir::ir::JumpTarget {
            block: s.found,
            args: Default::default(),
        }),
    );
    for b in [s.head, s.body] {
        f.set_term(b, Terminator::Unreachable);
        for v in std::mem::take(&mut f.blocks[b.index()].insts) {
            f.mark_dead(v);
        }
    }
    Some(())
}

pub(super) fn fold(f: &mut Function) -> bool {
    if !cfg!(target_endian = "little") || !f.has_loops || !f.slots.iter().any(|s| s.size == 8) {
        return false;
    }
    for i in 1..f.blocks.len() {
        if f.blocks[i].loop_depth != 0
            && let Some(s) = search(f, BlockId(i as u32))
            && replace(f, s).is_some()
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests;
