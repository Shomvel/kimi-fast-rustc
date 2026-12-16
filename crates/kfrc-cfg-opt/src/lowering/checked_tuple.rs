//! A checked integer operation produces two logical values. For a small tuple,
//! storing its result register as a word would overwrite the flag with padding
//! or sign-extension bits. Use the normal aggregate layout for physical users.

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{BinaryOp, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, Function, InstRec, Opcode, Terminator, ValueFact, ValueId, decode_binop,
};

// The unchecked expression is defined only for the non-overflowing
// result. Operand canonicalization may commute one side but not the other.
fn matches_low_word(check: InstRec, r: InstRec) -> bool {
    if r.op != Opcode::BinOp || r.is_dead() || r.is_pinned() {
        return false;
    }
    let same = r.a == check.a && r.b == check.b;
    match (decode_binop(check.aux), decode_binop(r.aux)) {
        (BinaryOp::AddWithOverflow, BinaryOp::AddUnchecked)
        | (BinaryOp::MulWithOverflow, BinaryOp::MulUnchecked) => {
            same || (r.a == check.b && r.b == check.a)
        }
        (BinaryOp::SubWithOverflow, BinaryOp::SubUnchecked) => same,
        _ => false,
    }
}

// Forwarding a field load may change its nominal type from usize to
// u64. The checked word and the repeated expression still share the
// exact same SSA inputs. Compare machine widths and signedness, never
// accept pointers or narrow integers even when represented in a GPR.
fn word_sign(f: &Function, v: ValueId) -> Option<bool> {
    match f.types.shape(f.ty(v)) {
        TypeShape::Int { width, signed } if width.bits(64) == 64 => Some(*signed),
        _ => None,
    }
}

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
        let Some(signed) = word_sign(f, ValueId(check.a)) else {
            continue;
        };
        if word_sign(f, ValueId(check.b)) != Some(signed) {
            continue;
        }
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
            if matches_low_word(check, r) && word_sign(f, v) == Some(signed) {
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
    if !f.slots.is_empty()
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("checked_slot")
        && forward_private_fields(f, &defs)
    {
        f.recompute_uses();
    }
    // With only logical projections, avoid materializing a temporary in ABI lowering.
    for &v in defs.keys() {
        if f.inst(v).uses == 0 {
            f.inst_mut(v).mark_dead();
        }
    }
}

// A small checked tuple often survives as Store(pair); Load(&pair.1).
// An ABI word cannot represent the two logical outputs before packing.
// Prove that the temporary has no physical users, then project the original
// checked instruction directly instead of packing and unpacking via memory.
fn forward_private_fields(f: &mut Function, defs: &HashMap<ValueId, [ValueId; 3]>) -> bool {
    let mut roots = vec![0u8; f.slots.len()];
    for b in &f.blocks {
        for &v in &b.insts {
            let r = f.inst(v);
            if !r.is_dead() && r.op == Opcode::SlotAddr {
                let n = &mut roots[r.aux as usize];
                *n = n.saturating_add(1);
            }
        }
    }
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        for i in 0..f.blocks[bi].insts.len() {
            let v = f.blocks[bi].insts[i];
            let store = f.inst(v);
            if store.is_dead()
                || store.op != Opcode::Store
                || store.aux != 0
                || !store.alias.is_local()
            {
                continue;
            }
            let pair = ValueId(store.b);
            let Some(&[raw, ..]) = defs.get(&pair) else {
                continue;
            };
            let addr = ValueId(store.a);
            let base = f.inst(addr);
            if base.op != Opcode::SlotAddr || base.uses != 2 || roots[base.aux as usize] != 1 {
                continue;
            }
            let slot = &f.slots[base.aux as usize];
            if slot.is_indirect_ret
                || slot.ty != f.ty(pair)
                || slot.alias != store.alias
                || f.types
                    .size_align(slot.ty)
                    .is_none_or(|s| s.size != u64::from(slot.size))
            {
                continue;
            }
            // Require an immediate projection and ordinary load. In
            // particular, never cross storage markers or a pinned read.
            let [field, load, ..] = f.blocks[bi].insts[i + 1..] else {
                continue;
            };
            let ptr = f.inst(field);
            let read = f.inst(load);
            if ptr.op != Opcode::FieldAddr
                || ptr.a != addr.0
                || ptr.uses != 1
                || ptr.is_dead()
                || ptr.is_pinned()
                || read.op != Opcode::Load
                || read.is_dead()
                || read.is_pinned()
                || read.a != field.0
                || read.aux != 0
                || read.alias != store.alias
            {
                continue;
            }
            let Some(index) = (0..=1).find(|&index| {
                f.types.field(slot.ty, None, index).is_some_and(|layout| {
                    layout.offset == u64::from(ptr.aux) && layout.ty == f.ty(load)
                })
            }) else {
                continue;
            };
            *f.inst_mut(load) =
                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, index, raw.0, 0);
            f.set_fact(load, ValueFact::Unknown);
            // A checked operation may be followed by its unchecked
            // equivalent feeding a select. The low word is identical
            // wherever unchecked arithmetic is defined.
            let check = f.inst(raw);
            let result_ty = f.ty(ValueId(check.a));
            if f.scalar_int_info(result_ty).is_some_and(|(w, _)| w == 32) {
                for j in i + 3..(i + 12).min(f.blocks[bi].insts.len()) {
                    let val = f.blocks[bi].insts[j];
                    let r = f.inst(val);
                    if matches_low_word(check, r) && f.ty(val) == result_ty {
                        *f.inst_mut(val) =
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, raw.0, 0);
                        f.set_fact(val, ValueFact::Unknown);
                    }
                }
            }
            for dead in [addr, v, field] {
                f.mark_dead(dead);
            }
            changed = true;
        }
    }
    changed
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
    for (checked, unchecked) in [
        (BinaryOp::AddWithOverflow, BinaryOp::AddUnchecked),
        (BinaryOp::MulWithOverflow, BinaryOp::MulUnchecked),
    ] {
        let mut commuted = swapped.clone();
        commuted.inst_mut(sub).aux = encode_binop(checked);
        commuted.inst_mut(value).aux = encode_binop(unchecked);
        let mut wrong = commuted.clone();
        wrong.inst_mut(value).b = y.0;
        assert!(!reuse_checked_word(&mut wrong));
        assert!(reuse_checked_word(&mut commuted));
        assert_eq!(commuted.inst(value).op, Opcode::ExtractWord);
        assert_eq!(commuted.inst(value).a, sub.0);
    }
    // Real lowered field loads use u64 while the literal, result and
    // pair keep their source usize type. Mixed signedness/width must not
    // silently become a checked word.
    let mut field = f.clone();
    let pointer_word = field.types.intern_shape(TypeShape::Int {
        width: IntegerWidth::Pointer,
        signed: false,
    });
    let checked_ty = field
        .types
        .intern_shape(TypeShape::Tuple(vec![pointer_word, flag]));
    field.set_ty(y, pointer_word);
    field.param_tys[1] = pointer_word;
    field.set_ty(sub, checked_ty);
    field.set_ty(value, pointer_word);
    field.return_ty = pointer_word;
    field.inst_mut(sub).aux = encode_binop(BinaryOp::AddWithOverflow);
    field.inst_mut(value).aux = encode_binop(BinaryOp::AddUnchecked);
    for (width, signed) in [(IntegerWidth::W32, false), (IntegerWidth::W64, true)] {
        let mut bad = field.clone();
        let other = bad.types.intern_shape(TypeShape::Int { width, signed });
        bad.set_ty(x, other);
        assert!(!reuse_checked_word(&mut bad));
    }
    let before = field.clone();
    assert!(reuse_checked_word(&mut field));
    for g in [&before, &field] {
        use kfrc_cfg_ir::eval::{EvalValue, eval_function};
        for a in [0u64, 1, 1 << 32, 1 << 63, u64::MAX - 1, u64::MAX] {
            for b in [0, 1, 2, u64::MAX] {
                let args = [EvalValue::Scalar(a), EvalValue::Scalar(b)];
                let out = eval_function(g, &args, &Default::default()).unwrap().value;
                assert_eq!(out, EvalValue::Scalar(a.checked_add(b).unwrap_or(b)));
            }
        }
    }

    assert!(reuse_checked_word(&mut f));
    assert_eq!(f.inst(value).op, Opcode::ExtractWord);
    assert_eq!((f.inst(value).a, f.inst(value).aux), (sub.0, 0));
    assert_eq!(f.inst(cond).aux, 1);
}
