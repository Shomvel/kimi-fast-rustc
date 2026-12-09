//! A checked integer operation produces two logical values. For a small tuple,
//! storing its result register as a word would overwrite the flag with padding
//! or sign-extension bits. Use the normal aggregate layout for physical users.

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{Function, InstRec, Opcode, ValueFact, ValueId};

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
