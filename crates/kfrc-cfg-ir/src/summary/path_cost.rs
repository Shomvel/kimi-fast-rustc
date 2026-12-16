use super::mem_access_bytes;
use crate::ir::{Function, InstRec, Opcode, ValueId};

#[inline]
pub(super) fn residual_cost(func: &Function, v: ValueId, rec: InstRec) -> u32 {
    match rec.op {
        Opcode::Copy
        | Opcode::Assume
        | Opcode::Escape
        | Opcode::StorageLive
        | Opcode::StorageDead
        | Opcode::PackWords
        | Opcode::ExtractWord
        | Opcode::MakeSlice
        | Opcode::SlicePtr
        | Opcode::SliceLen
        | Opcode::Const
        | Opcode::Param
        | Opcode::BlockParam
        | Opcode::SlotAddr => 0,
        Opcode::Cast
            if matches!(
                crate::ir::decode_cast(rec.aux),
                kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
            ) =>
        {
            0
        }
        Opcode::Load => {
            let sz = mem_access_bytes(func, func.ty(v));
            sz.div_ceil(8).clamp(1, 4)
        }
        Opcode::Store => {
            let sz = mem_access_bytes(func, func.ty(ValueId(rec.b)));
            sz.div_ceil(8).clamp(1, 4)
        }
        Opcode::CopyBytes => 4,
        Opcode::Call => {
            let callee = &func.callees[rec.aux as usize];
            if callee.atomic_kind.is_some() {
                2
            } else {
                4 + rec.b.min(6)
            }
        }
        Opcode::CallIndirect => 6 + rec.b.min(6),
        Opcode::InlineAsm => 4 + rec.b.min(6),
        Opcode::BinOp => match crate::ir::decode_binop(rec.aux) {
            kfrc_body::BinaryOp::Div | kfrc_body::BinaryOp::Rem => 3,
            _ => 1,
        },
        Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3 => 1,
        _ => 1,
    }
}

/// Estimate work on one invocation, treating unprofiled hot successors
/// equally. Shared tails are paid once. Reject cycles even if loop metadata
/// has not been refreshed. Physical text size is a separate constraint.
pub fn mean_hot_path(func: &Function) -> Option<f64> {
    let mut work = vec![None; func.blocks.len()];
    for bb in func.compute_rpo().into_iter().rev() {
        let block = &func.blocks[bb.index()];
        let mut count = 0;
        let mut total = 0.0;
        let mut cycle = false;
        block.term.for_each_target(|edge| {
            let next = edge.block.index();
            if let Some(cost) = work[next] {
                if !func.blocks[next].infrequent() {
                    count += 1;
                    total += cost;
                }
            } else {
                cycle = true;
            }
        });
        if cycle {
            return None;
        }
        let mut cost = total / f64::from(count.max(1));
        if !block.infrequent() {
            for &v in &block.insts {
                let rec = func.inst(v);
                if !rec.is_dead() {
                    cost += f64::from(residual_cost(func, v, rec));
                }
            }
        }
        work[bb.index()] = Some(cost);
    }
    work.first().copied().flatten()
}

#[test]
fn separate_alternatives_from_shared_work_and_reject_backedges() {
    use crate::ir::{JumpTarget, Terminator, ValueFact};
    use kfrc_body::{BinaryOp, FunctionAbi, IntegerWidth, PassMode, RecordedTypes, TypeShape};
    let mut types = RecordedTypes::new();
    let ty = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let bit = types.intern_shape(TypeShape::Bool);
    let mut f = Function::new(
        "dispatch",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        ty,
        types,
    );
    let x = f.add_param(ty, ValueFact::Unknown, 0);
    let y = f.add_param(ty, ValueFact::Unknown, 0);
    let [entry, left, right, tail] = std::array::from_fn(|_| f.new_block());
    let edge = |block| JumpTarget {
        block,
        args: Default::default(),
    };
    let cond = f.append_inst(
        entry,
        InstRec::binop(BinaryOp::Lt, false, x.0, y.0),
        bit,
        ValueFact::Unknown,
    );
    f.set_term(
        entry,
        Terminator::Branch {
            cond,
            then_target: edge(left),
            else_target: edge(right),
        },
    );
    let val = f.add_block_param(tail, ty);
    for (bb, op) in [(left, BinaryOp::Add), (right, BinaryOp::Div)] {
        let result = f.append_inst(
            bb,
            InstRec::binop(op, false, x.0, y.0),
            ty,
            ValueFact::Unknown,
        );
        let args = f.push_edge_args(&[result]);
        f.set_term(bb, Terminator::Goto(JumpTarget { block: tail, args }));
    }
    let ret = f.append_inst(
        tail,
        InstRec::binop(BinaryOp::Sub, false, val.0, x.0),
        ty,
        ValueFact::Unknown,
    );
    f.set_term(tail, Terminator::Return(Some(ret)));
    assert_eq!(mean_hot_path(&f), Some(4.0)); // cmp + (add or divide) + sub
    f.blocks[right.index()].cold_path_hint = true;
    assert_eq!(mean_hot_path(&f), Some(3.0));
    f.set_term(right, Terminator::Goto(edge(right)));
    assert_eq!(mean_hot_path(&f), None);
}
