//! A checked integer operation produces two logical values. For a small tuple,
//! storing its result register as a word would overwrite the flag with padding
//! or sign-extension bits. Use the normal aggregate layout for physical users.

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{BinaryOp, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, Function, InstRec, Opcode, Terminator, ValueFact, ValueId, decode_binop,
};

// checked_add and friends can lower to an overflow test followed by
// unchecked arithmetic in the success block. Keep the flags and use
// the low result already produced by the checked operation.
pub(super) fn reuse_checked_word(f: &mut Function) -> bool {
    let mut preds = None;
    let mut changed = false;
    for i in 0..f.blocks.len() {
        let Terminator::Branch {
            cond, else_target, ..
        } = f.blocks[i].term
        else {
            continue;
        };
        let flag = f.inst(cond);
        if flag.op != Opcode::ExtractWord || flag.aux != 1 {
            continue;
        }
        let pair = ValueId(flag.a);
        let check = f.inst(pair);
        if check.op != Opcode::CheckedBinOp {
            continue;
        }
        let ty = f.ty(ValueId(check.a));
        if !matches!(f.types.shape(ty), TypeShape::Int { width, .. } if width.bits(64) == 64)
            || f.ty(ValueId(check.b)) != ty
        {
            continue;
        }
        let op = match decode_binop(check.aux) {
            BinaryOp::AddWithOverflow => BinaryOp::AddUnchecked,
            BinaryOp::SubWithOverflow => BinaryOp::SubUnchecked,
            BinaryOp::MulWithOverflow => BinaryOp::MulUnchecked,
            _ => continue,
        };
        let dst = else_target.block;
        if dst == BlockId(0)
            || dst.index() == i
            || preds.get_or_insert_with(|| f.predecessors())[dst.index()] != [BlockId(i as u32)]
        {
            continue;
        }
        for j in 0..f.blocks[dst.index()].insts.len() {
            let v = f.blocks[dst.index()].insts[j];
            let r = f.inst(v);
            if !r.is_dead()
                && !r.is_pinned()
                && r.op == Opcode::BinOp
                && decode_binop(r.aux) == op
                && r.a == check.a
                && r.b == check.b
                && f.ty(v) == ty
            {
                *f.inst_mut(v) = InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, pair.0, 0);
                f.set_fact(v, ValueFact::Unknown);
                changed = true;
            }
        }
    }
    changed
}

pub(super) fn materialize_compact_results(f: &mut Function) {
    let mut defs = HashMap::default();
    for i in 0..f.num_insts() {
        let v = ValueId(i as u32);
        let rec = f.inst(v);
        if rec.is_dead() || rec.op != Opcode::CheckedBinOp {
            continue;
        }
        let ty = f.ty(v);
        if !f.types.size_align(ty).is_some_and(|s| s.size <= 8) {
            continue;
        }
        let (Some(value), Some(flag)) = (f.types.field(ty, None, 0), f.types.field(ty, None, 1))
        else {
            continue;
        };
        if value.ty != f.ty(ValueId(rec.a)) || !matches!(f.types.shape(flag.ty), TypeShape::Bool) {
            continue;
        }
        let raw = f.alloc_inst(rec, ty, ValueFact::Unknown);
        let [lo, overflow] = [(0, value.ty), (1, flag.ty)].map(|(index, field_ty)| {
            f.alloc_inst(
                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, index, raw.0, 0),
                field_ty,
                ValueFact::Unknown,
            )
        });
        let (start, len) = f.push_extra(&[lo.0, overflow.0]);
        *f.inst_mut(v) = InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, start, len);
        f.set_fact(v, ValueFact::Unknown);
        defs.insert(v, [raw, lo, overflow]);
    }
    if defs.is_empty() {
        return;
    }
    for bi in 0..f.blocks.len() {
        let old = std::mem::take(&mut f.blocks[bi].insts);
        let mut insts = Vec::with_capacity(old.len());
        for v in old {
            if let Some(&fields) = defs.get(&v) {
                insts.extend(fields);
            } else {
                let r = f.inst_mut(v);
                if matches!(r.op, Opcode::Field | Opcode::ExtractWord)
                    && r.aux <= 1
                    && let Some(&[raw, ..]) = defs.get(&ValueId(r.a))
                {
                    r.op = Opcode::ExtractWord;
                    r.a = raw.0;
                }
            }
            insts.push(v);
        }
        f.blocks[bi].insts = insts;
    }
    f.recompute_uses();
    // With only logical projections, avoid materializing a temporary in ABI lowering.
    for &v in defs.keys() {
        if f.inst(v).uses == 0 {
            f.inst_mut(v).mark_dead();
        }
    }
}

#[test]
fn checked_sub_reuses_only_the_matching_success_word() {
    use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes};
    use kfrc_cfg_ir::ir::{JumpTarget, RangeU32, encode_binop};

    let mut types = RecordedTypes::new();
    let word = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let flag = types.intern_shape(TypeShape::Bool);
    let pair = types.intern_shape(TypeShape::Tuple(vec![word, flag]));
    let mut f = Function::new(
        "sub",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let [x, y] = [(); 2].map(|_| f.add_param(word, ValueFact::Unknown, 0));
    let [entry, ok, err] = [(); 3].map(|_| f.new_block());
    let sub = f.append_inst(
        entry,
        InstRec::new(
            Opcode::CheckedBinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::SubWithOverflow),
            x.0,
            y.0,
        ),
        pair,
        ValueFact::Unknown,
    );
    let cond = f.append_inst(
        entry,
        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, sub.0, 0),
        flag,
        ValueFact::Unknown,
    );
    let edge = |block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    };
    f.set_term(
        entry,
        Terminator::Branch {
            cond,
            then_target: edge(err),
            else_target: edge(ok),
        },
    );
    let value = f.append_inst(
        ok,
        InstRec::binop(BinaryOp::SubUnchecked, false, x.0, y.0),
        word,
        ValueFact::Unknown,
    );
    f.set_term(ok, Terminator::Return(Some(value)));
    f.set_term(err, Terminator::Return(Some(y)));

    let mut shared = f.clone();
    shared.set_term(err, Terminator::Goto(edge(ok)));
    assert!(!reuse_checked_word(&mut shared));
    let mut swapped = f.clone();
    swapped.inst_mut(value).a = y.0;
    swapped.inst_mut(value).b = x.0;
    assert!(!reuse_checked_word(&mut swapped));
    assert!(reuse_checked_word(&mut f));
    assert_eq!(f.inst(value).op, Opcode::ExtractWord);
    assert_eq!((f.inst(value).a, f.inst(value).aux), (sub.0, 0));
    assert_eq!(f.inst(cond).aux, 1);
}
