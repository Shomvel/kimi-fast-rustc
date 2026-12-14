//! A returned enum is sometimes unpacked into scalar lanes, then immediately
//! merged with constants for its fieldless variant. Delay payload loads until
//! the edge that passes them. Keep the slot lifetime and the callee ABI intact.
use kfrc_body::{BinaryOp, TypeOracle, TypeShape};
use kfrc_cfg_ir::PassEnv;
use kfrc_cfg_ir::ir::{
    BlockId, Function, JumpTarget, Opcode, RangeU32, SlotId, Terminator, ValueId, decode_binop,
};

mod retest;
#[cfg(test)]
#[path = "sret_edge/tests.rs"]
mod split_tests;
mod word;

// The last call wrote a local return slot. From the call to the branch there
// are only ordinary loads from it, literals, and the compare. A store, call,
// pinned access or lifetime boundary would invalidate this snapshot.
fn snapshot(f: &Function, head: BlockId) -> Option<(ValueId, &[ValueId])> {
    let block = &f.blocks[head.index()];
    let Terminator::Branch { cond, .. } = block.term else {
        return None;
    };
    let insts = &block.insts;
    let pos = insts.iter().rposition(|&v| {
        let r = f.inst(v);
        !r.is_dead() && r.op == Opcode::Call
    })?;
    let call = insts[pos];
    let cr = f.inst(call);
    let addr = ValueId(*f.extra_slice(cr.a, cr.b).first()?);
    let slot = f.inst(addr);
    if slot.op != Opcode::SlotAddr || f.is_slot_retired(SlotId(slot.aux)) {
        return None;
    }
    let decl = &f.slots[slot.aux as usize];
    if decl.is_indirect_ret
        || !decl.alias.is_local()
        || !matches!(f.types.shape(f.ty(call)), TypeShape::PlaceAddress { pointee } if *pointee == decl.ty)
    {
        return None;
    }
    let after = &insts[pos + 1..];
    after
        .iter()
        .all(|&v| {
            let r = f.inst(v);
            r.is_dead()
                || (!r.is_pinned()
                    && match r.op {
                        Opcode::Const => true,
                        Opcode::BinOp => v == cond,
                        Opcode::Load => r.a == addr.0 && r.alias == decl.alias,
                        _ => false,
                    })
        })
        .then_some((addr, after))
}

pub(super) fn sink_result_lanes(f: &mut Function) {
    if f.slots.is_empty() || f.callees.is_empty() {
        return;
    }
    let env = PassEnv::get();
    if !env.is_disabled("sret_retest") {
        retest::thread(f);
    }
    if !env.is_disabled("sret_word") {
        word::fold(f);
    }
    let mut counted = false;
    for bi in 0..f.blocks.len() {
        let bb = BlockId(bi as u32);
        let Terminator::Branch {
            cond,
            mut then_target,
            mut else_target,
        } = f.blocks[bi].term
        else {
            continue;
        };
        if then_target.block != else_target.block || then_target.args.len < 2 {
            continue;
        }
        let plain = |t: JumpTarget| {
            f.edge_arg_slice(t.args)
                .iter()
                .all(|&a| f.inst(a).op == Opcode::Const)
        };
        let payload_edge = match (plain(then_target), plain(else_target)) {
            (false, true) => &mut then_target,
            (true, false) => &mut else_target,
            _ => continue,
        };
        let cmp = f.inst(cond);
        if cmp.op != Opcode::BinOp || !matches!(decode_binop(cmp.aux), BinaryOp::Eq | BinaryOp::Ne)
        {
            continue;
        }
        let (tag, literal) = (ValueId(cmp.a), ValueId(cmp.b));
        let load = f.inst(tag);
        if load.op != Opcode::Load || f.inst(literal).op != Opcode::Const {
            continue;
        }
        let addr = ValueId(load.a);
        let slot = f.inst(addr);
        if slot.op != Opcode::SlotAddr || !load.alias.is_local() {
            continue;
        }
        let decl = &f.slots[slot.aux as usize];
        let size = decl.size;
        let Some(tag_info) = f.types.enum_layout(decl.ty).and_then(|e| e.tag) else {
            continue;
        };
        if load.aux as u64 != tag_info.offset
            || load.alias != decl.alias
            || f.types.size_align(tag_info.ty).map(|s| s.size)
                != f.types.size_align(f.ty(tag)).map(|s| s.size)
        {
            continue;
        }

        let Some((base, after)) = snapshot(f, bb) else {
            continue;
        };
        if base != addr || !after.contains(&tag) {
            continue;
        }
        let start = f.blocks[bi].insts.len() - after.len();

        if !counted {
            f.recompute_uses();
            counted = true;
        }
        let args = f.edge_arg_slice(payload_edge.args);
        let lanes: Vec<_> = f.blocks[bi].insts[start..]
            .iter()
            .copied()
            .filter(|&v| {
                let r = f.inst(v);
                v != tag
                    && !r.is_dead()
                    && r.op == Opcode::Load
                    && r.uses == 1
                    && args.contains(&v)
                    && f.types.size_align(f.ty(v)).is_some_and(|s| {
                        s.size <= 8 && u64::from(r.aux) + s.size <= u64::from(size)
                    })
            })
            .collect();
        if lanes.is_empty() {
            continue;
        }
        let edge = f.new_block();
        f.blocks[edge.index()].loop_depth = f.blocks[bi].loop_depth;
        f.blocks[edge.index()].required_features = f.blocks[bi].required_features;
        f.blocks[bi].insts.retain(|v| !lanes.contains(v));
        f.blocks[edge.index()].insts = lanes;
        f.set_term(edge, Terminator::Goto(*payload_edge));
        *payload_edge = JumpTarget {
            block: edge,
            args: RangeU32::EMPTY,
        };
        f.set_term(
            bb,
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            },
        );
    }
}

#[cfg(test)]
#[path = "sret_edge_tests.rs"]
mod tests;
