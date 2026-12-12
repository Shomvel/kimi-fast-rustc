//! Partially inline a checked arithmetic producer when both outcomes
//! are known. Keep the real call on overflow to build the full residual.
//! The fast edge needs neither an initialized return place nor a tag load.
use super::*;
use kfrc_body::TyId;
use kfrc_body::fx_hash::HashMap;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{InstRec, ValueFact};

#[derive(Clone, Copy)]
struct Checked {
    op: u32,
    pair: TyId,
    flag: TyId,
    ok: u64,
}

fn summary(caller: &mut Function, raw: &Function, callees: &dyn CalleeProvider) -> Option<Checked> {
    let sym = &raw.symbol;
    if raw.abi.c_variadic
        || raw.has_loops
        || raw.param_values.len() != 3
        || raw.blocks.len() != 1
        || raw.num_insts() > 32
        || callees.is_no_inline(sym)
        || callees.is_cold_preserve_most(sym)
        || callees.protect_exported_sole_wrappers(sym)
        || sym == &caller.symbol
        || !callees.are_target_features_compatible(&caller.symbol, sym)
    {
        return None;
    }
    let TypeShape::PlaceAddress { pointee } = *raw.types.shape(raw.return_ty) else {
        return None;
    };
    raw.types.semantic().result_err(pointee)?;
    // The shared body may still call checked arithmetic and an option
    // adapter. Reuse normal simplification to prove that drop glue is dead.
    // pre_inline_fast does not itself run result forwarding.
    let (f, _) =
        crate::optimize_function(raw.clone(), callees, crate::OptConfig::pre_inline_fast());
    prove(caller, &f)
}

fn prove(caller: &mut Function, f: &Function) -> Option<Checked> {
    let &[out, x, y] = f.param_values.as_slice() else {
        return None;
    };
    if f.ty(out) != f.return_ty || !word(f, x) || !word(f, y) {
        return None;
    }
    let entry = &f.blocks[0];
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = entry.term
    else {
        return None;
    };
    let flag = f.inst(cond);
    if flag.op != Opcode::Field
        || flag.aux != 1
        || !matches!(f.types.shape(f.ty(cond)), TypeShape::Bool)
    {
        return None;
    }
    let pair = ValueId(flag.a);
    let check = f.inst(pair);
    if check.op != Opcode::CheckedBinOp
        || check.a != x.0
        || check.b != y.0
        || check.is_signed()
        || !matches!(
            decode_binop(check.aux),
            BinaryOp::AddWithOverflow | BinaryOp::SubWithOverflow | BinaryOp::MulWithOverflow
        )
    {
        return None;
    }
    for &v in &entry.insts {
        let r = f.inst(v);
        if r.is_dead()
            || r.is_pinned()
            || !matches!(
                r.op,
                Opcode::Const | Opcode::SlotAddr | Opcode::CheckedBinOp | Opcode::Field
            )
        {
            return None;
        }
    }

    let success = &f.blocks[else_target.block.index()];
    let overflow = &f.blocks[then_target.block.index()];
    let (Terminator::Goto(a), Terminator::Goto(b)) = (&success.term, &overflow.term) else {
        return None;
    };
    let join = &f.blocks[a.block.index()];
    if a != b
        || !join.insts.is_empty()
        || !matches!(join.term, Terminator::Return(Some(v)) if v == out)
        || !a.args.is_empty()
        || !then_target.args.is_empty()
        || !else_target.args.is_empty()
    {
        return None;
    }

    let mut ok = None;
    let mut payload = false;
    for &v in &success.insts {
        let r = f.inst(v);
        if r.is_dead() {
            return None;
        }
        match r.op {
            Opcode::Const if !r.is_pinned() => {}
            Opcode::Escape if f.inst(ValueId(r.a)).op == Opcode::SlotAddr => {}
            Opcode::Store if r.a == out.0 && r.aux == 0 => ok = Some(literal(f, ValueId(r.b))?),
            Opcode::Store if r.a == out.0 && r.aux == 8 => {
                let data = f.inst(ValueId(r.b));
                if data.op != Opcode::Field
                    || data.a != pair.0
                    || data.aux != 0
                    || !word(f, ValueId(r.b))
                {
                    return None;
                }
                payload = true;
            }
            _ => return None,
        }
    }
    if !payload {
        return None;
    }
    // The overflow block copies a private aggregate to the return place.
    // Prove its first word without speculating about the other bytes.
    let TypeShape::PlaceAddress { pointee } = *f.types.shape(f.return_ty) else {
        return None;
    };
    let bytes = u32::try_from(f.types.size_align(pointee)?.size).ok()?;
    let (&last, init) = overflow.insts.split_last()?;
    let (dst, tmp) = copy(f, last, bytes)?;
    if dst != out || bytes < 16 {
        return None;
    }
    local(f, tmp, bytes)?;
    let mut err = None;
    for &v in init {
        let r = f.inst(v);
        if r.is_dead() {
            return None;
        }
        match r.op {
            Opcode::Const | Opcode::SlotAddr | Opcode::Load if !r.is_pinned() => {}
            Opcode::Store if r.a == tmp.0 && r.aux >= 8 => {}
            Opcode::Store if r.a == tmp.0 && r.aux == 0 => err = Some(literal(f, ValueId(r.b))?),
            _ => return None,
        }
    }
    let (ok, err) = (ok?, err?);
    if ok == err {
        return None;
    }
    let mut cache = HashMap::default();
    Some(Checked {
        op: check.aux,
        pair: caller.types.import_ty(&f.types, f.ty(pair), &mut cache),
        flag: caller.types.import_ty(&f.types, f.ty(cond), &mut cache),
        ok,
    })
}

pub(super) fn specialize(f: &mut Function, sites: &[Site], callees: &dyn CalleeProvider) {
    if sites.len() < 2 || kfrc_cfg_ir::PassEnv::get().is_disabled("checked_result") {
        return;
    }
    let mut repeats = vec![0usize; f.callees.len()];
    for site in sites {
        repeats[f.inst(site.producer).aux as usize] += 1;
    }
    let mut summaries = HashMap::default();
    for site in sites {
        let Some(super::Reads::Field(_, load)) = site.payload else {
            continue;
        };
        if !word(f, load) {
            continue;
        }
        let producer = f.inst(site.producer);
        let idx = producer.aux as usize;
        let decl = &f.callees[idx];
        if repeats[idx] < 2 || decl.atomic_kind.is_some() || decl.abi.c_variadic {
            continue;
        }
        let &[dst, x, y] = f.extra_slice(producer.a, producer.b) else {
            continue;
        };
        if dst != site.src.0 || !word(f, ValueId(x)) || !word(f, ValueId(y)) {
            continue;
        }
        let Some(raw) = callees.get_body(&decl.symbol) else {
            continue;
        };
        let TypeShape::PlaceAddress { pointee } = *raw.types.shape(raw.return_ty) else {
            continue;
        };
        let slot = &f.slots[f.inst(site.src).aux as usize];
        if f.types.shape(slot.ty) != raw.types.shape(pointee)
            || f.types.size_align(slot.ty) != raw.types.size_align(pointee)
        {
            continue;
        }
        let Terminator::Branch {
            cond, then_target, ..
        } = f.blocks[site.bb.index()].term
        else {
            continue;
        };
        if f.inst(cond).uses != 1 || f.inst(site.tag).uses != 1 {
            continue;
        }
        let Some(check) = *summaries
            .entry(idx)
            .or_insert_with(|| summary(f, raw, callees))
        else {
            continue;
        };
        if literal(f, ValueId(f.inst(cond).b)) != Some(check.ok) {
            continue;
        }
        // Reuse the tag and condition SSA definitions. The caller already
        // branches on tag != success and each use has a single-entry arm.
        *f.inst_mut(site.tag) =
            InstRec::new(Opcode::CheckedBinOp, AliasDomain::NONE, check.op, x, y);
        f.set_ty(site.tag, check.pair);
        f.set_fact(site.tag, ValueFact::Unknown);
        *f.inst_mut(cond) = InstRec::new(Opcode::Field, AliasDomain::NONE, 1, site.tag.0, 0);
        f.set_ty(cond, check.flag);
        f.set_fact(cond, ValueFact::Unknown);
        *f.inst_mut(load) = InstRec::new(Opcode::Field, AliasDomain::NONE, 0, site.tag.0, 0);
        f.set_fact(load, ValueFact::Unknown);
        f.blocks[site.bb.index()]
            .insts
            .retain(|&v| v != site.producer);
        f.blocks[then_target.block.index()]
            .insts
            .insert(0, site.producer);
    }
}

#[cfg(test)]
#[path = "checked_result_tests.rs"]
mod tests;
