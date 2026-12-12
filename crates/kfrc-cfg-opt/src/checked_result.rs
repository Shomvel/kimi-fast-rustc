//! Partially inline a checked arithmetic producer when both outcomes
//! are known. Keep the call on overflow unless only the tag is defined
//! and the residual conversion is a byte-for-byte identity.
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
    tag_only: Option<u64>,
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
    // The single-block input cannot itself contain a forwarding site.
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
        tag_only: tag_only_error(f, tmp, init, bytes).then_some(err),
    })
}

// The entry proof excludes all writes. On overflow, accept only a
// single tag plus word copies from fresh, otherwise untouched locals.
fn tag_only_error(f: &Function, tmp: ValueId, init: &[ValueId], bytes: u32) -> bool {
    let mut tag = false;
    for &v in init {
        let r = f.inst(v);
        match r.op {
            Opcode::Const | Opcode::SlotAddr => {}
            Opcode::Load => {
                let base = ValueId(r.a);
                if !word(f, v)
                    || r.aux > bytes - 8
                    || local(f, base, bytes).is_none_or(|s| s.0 == f.inst(tmp).aux)
                {
                    return false;
                }
            }
            Opcode::Store if r.a == tmp.0 && r.aux == 0 && !tag => tag = true,
            Opcode::Store if r.a == tmp.0 && r.aux >= 8 && r.aux <= bytes - 8 => {
                let load = ValueId(r.b);
                if f.inst(load).op != Opcode::Load || !init.contains(&load) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    tag
}

// Look through a by-value residual conversion only when the temporary
// cannot escape and the callee merely relays its input to the result.
fn residual_destination(
    f: &Function,
    site: &Site,
    error: BlockId,
    addresses: &[u8],
    callees: &dyn CalleeProvider,
) -> Option<(ValueId, ValueId)> {
    let &[out, arg, transfer, location, call] = f.blocks[error.index()].insts.as_slice() else {
        return None;
    };
    let bytes = f.slots[f.inst(site.src).aux as usize].size;
    let r = f.inst(call);
    let temp = local(f, arg, bytes)?;
    if transfer != site.residual
        || r.op != Opcode::Call
        || r.uses != 0
        || f.inst(location).op != Opcode::Const
        || f.inst(arg).uses != 2
        || addresses[temp.index()] != 1
        || slot_addr(f, out, bytes)? == temp
        || f.ty(call) != f.ty(out)
        || f.extra_slice(r.a, r.b) != [out.0, arg.0, location.0]
        || copy(f, transfer, bytes)? != (arg, site.src)
    {
        return None;
    }
    let g = adapter_body(f, call, callees)?;
    let &[dst, src, _] = g.param_values.as_slice() else {
        return None;
    };
    let [block] = g.blocks.as_slice() else {
        return None;
    };
    let &[n, tmp, a, b] = block.insts.as_slice() else {
        return None;
    };
    if g.abi.c_variadic
        || g.inst(n).op != Opcode::Const
        || !matches!(block.term, Terminator::Return(Some(v)) if v == dst)
        || block.insts.iter().any(|&v| g.inst(v).is_dead())
        || copy(g, a, bytes)? != (tmp, src)
        || copy(g, b, bytes)? != (dst, tmp)
    {
        return None;
    }
    slot_addr(g, tmp, bytes)?;
    Some((out, call))
}

pub(super) fn specialize(
    f: &mut Function,
    sites: &[Site],
    addresses: &[u8],
    callees: &dyn CalleeProvider,
) {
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
        if let Some(tag) = check.tag_only
            && let Some((out, call)) =
                residual_destination(f, site, then_target.block, addresses, callees)
        {
            let c = f.add_const(kfrc_cfg_ir::ir::ConstData::Scalar(u128::from(tag)));
            let value = site.residual;
            *f.inst_mut(value) = InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0);
            f.set_ty(value, f.ty(load));
            f.set_fact(value, ValueFact::Const(tag));
            let alias = f.ptr_access_alias(out);
            *f.inst_mut(call) = InstRec::new(Opcode::Store, alias, 0, out.0, value.0);
            f.set_ty(call, f.ty(load));
            f.set_fact(call, ValueFact::Unknown);
            f.inst_mut(site.producer).mark_dead();
            continue;
        }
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
