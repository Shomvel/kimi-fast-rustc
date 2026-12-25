//! Forward the stored scalar instead of passing a private temporary's
//! address. This is an agreement between *all* call sites and the body,
//! not a guess at the layout of a closure or the validity of a reference.
//! The physical ABI stays one Direct GPR; no speculative read is added.
use super::{FxHashMap, HashSet};
use crate::util::integer;
use kfrc_body::{PassMode, TypeOracle, TypeShape};
use kfrc_cfg_ir::{
    LirFunction,
    alias::AliasDomain,
    ir::{BlockId, CallingConv, DomTree, Function, Opcode, SlotId, ValueFact, ValueId},
    verify::VerifyError,
};

const MAX_SITES: usize = 16;
const MAX_INSTRUCTIONS: usize = 8192;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
struct Site<'a> {
    caller: &'a str,
    call: ValueId,
}

struct Actual {
    call: ValueId,
    arg: usize,
    address: ValueId,
    store: ValueId,
    value: ValueId,
}

struct Formal {
    arg: usize,
    load: ValueId,
}

#[derive(Default)]
struct Edits {
    actuals: Vec<Actual>,
    formals: Vec<Formal>,
}

// Examine every live use, including successor arguments. Cached counts
// can predate the last L-IR cleanup and are not a proof of non-escape.
fn only_uses(f: &Function, target: ValueId, expected: usize) -> bool {
    let mut count = 0;
    let mut note = |v| count += usize::from(v == target);
    for b in &f.blocks {
        for &v in &b.insts {
            if !f.inst(v).is_dead() {
                f.for_each_operand(v, &mut note);
            }
        }
        f.for_each_term_operand(&b.term, &mut note);
    }
    count == expected
}

fn candidate(f: &Function) -> bool {
    f.calling_conv == CallingConv::SysV
        && !f.abi.c_variadic
        && matches!(
            f.abi.ret,
            PassMode::Direct | PassMode::DirectScalar(_) | PassMode::Ignore
        )
        && f.param_values.len() == f.abi.args.len()
        && (1..=6).contains(&f.param_values.len())
        && f.abi.args.iter().all(|m| m.is_direct())
        && f.num_insts() <= MAX_INSTRUCTIONS
        && f.inline_asms.is_empty()
        // Leaf-only: no direct, mutual or callback recursion to reason about.
        && !f.insts().iter().any(|r| !r.is_dead()
            && matches!(r.op, Opcode::Call | Opcode::CallIndirect))
}

fn formal(f: &Function, arg: usize) -> Option<Formal> {
    let p = f.param_values[arg];
    if f.abi.args[arg] != PassMode::Direct
        || f.owned_move_params & (1 << arg) != 0
        || f.inst(p).uses != 1
        || f.inst(p).is_pinned()
        || f.types.size_of(f.ty(p))? != 8
        || matches!(f.types.shape(f.ty(p)), TypeShape::PlaceAddress { .. })
    {
        return None;
    }
    let load = f.blocks.iter().flat_map(|b| &b.insts).copied().find(|&v| {
        let r = f.inst(v);
        r.op == Opcode::Load && r.a == p.0 && r.aux == 0 && !r.is_pinned() && !r.is_dead()
    })?;
    if integer(f, load)?.0 != 64 || f.types.size_of(f.ty(load))? != 8 || !only_uses(f, p, 1) { return None; }
    Some(Formal { arg, load })
}

fn actual(f: &Function, call: ValueId, callee: &Function, formal: &Formal) -> Option<Actual> {
    let r = f.inst(call);
    let d = &f.callees[r.aux as usize];
    if r.b as usize != callee.param_values.len()
        || d.abi != callee.abi
        || d.calling_conv != callee.calling_conv
        || d.atomic_kind.is_some()
        || f.symbol == callee.symbol
        || !f.inline_asms.is_empty()
        || f.num_insts() > MAX_INSTRUCTIONS
    {
        return None;
    }
    let arg = formal.arg;
    let address = ValueId(f.extra_slice(r.a, r.b)[arg]);
    let p = f.inst(address);
    if p.op != Opcode::SlotAddr || p.is_pinned() || p.uses != 2 || p.is_dead() { return None; }
    let slot = &f.slots[p.aux as usize];
    if slot.size != 8 || slot.is_indirect_ret || f.is_slot_retired(SlotId(p.aux)) { return None; }

    let mut store = None;
    let mut site = None;
    for (bi, b) in f.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        for (i, v, x) in f.live_positions(&b.insts) {
            if v == call {
                site = Some((bb, i));
            }
            if x.op == Opcode::SlotAddr && x.aux == p.aux && v != address { return None; }
            if x.op == Opcode::Store && x.a == address.0 {
                // Plain Store is pinned by construction. Volatile and
                // atomic writes are calls, never a plain Store.
                if store.is_some() || x.aux != 0 || x.flags != kfrc_cfg_ir::ir::inst_flags::PINNED { return None; }
                let value = ValueId(x.b);
                // A loop may update the value without rewriting the slot.
                // Require it to be defined with this store, or invariant.
                if !matches!(f.inst(value).op, Opcode::Param | Opcode::Const)
                    && !b.params.contains(&value)
                    && !b.insts[..i].contains(&value)
                {
                    return None;
                }
                store = Some((bb, i, v, value));
            }
        }
    }
    let (bb, pos, store, value) = store?;
    let (dest, at) = site?;
    if integer(f, value)? != integer(callee, formal.load)?
        || f.types.size_of(f.ty(value))? != 8
        || !only_uses(f, address, 2)
        || !(if bb == dest { pos < at } else { DomTree::build(f).dominates(bb, dest) })
    {
        return None;
    }
    Some(Actual { call, arg, address, store, value })
}

impl Edits {
    fn apply(self, f: &mut Function) {
        for a in self.actuals {
            let r = f.inst(a.call);
            let mut args = f.extra_slice(r.a, r.b).to_vec();
            args[a.arg] = a.value.0;
            let (start, _) = f.push_extra(&args);
            f.inst_mut(a.call).a = start;
            let slot = SlotId(f.inst(a.address).aux);
            f.mark_dead(a.store);
            f.mark_dead(a.address);
            f.retire_slot(slot);
        }
        if !self.formals.is_empty() {
            let mut rewrite = FxHashMap::default();
            for Formal { arg, load } in self.formals {
                let p = f.param_values[arg];
                let ty = f.ty(load);
                f.param_tys[arg] = ty;
                f.set_ty(p, ty);
                f.set_fact(p, ValueFact::Unknown);
                let alias = f.inst(p).alias;
                if let Some(id) = alias.unique_index() {
                    f.protected_unique_mask &= !(1 << id);
                } else if let Some(id) = alias.frozen_index() {
                    f.protected_frozen_mask &= !(1 << id);
                }
                f.inst_mut(p).alias = AliasDomain::NONE;
                f.frozen_ref_params &= !(1 << arg);
                if let Some(d) = f.deref_args.get_mut(arg) {
                    *d = 0;
                }
                rewrite.insert(load, p);
                f.mark_dead(load);
            }
            f.remap_all_operands(|v| rewrite.get(&v).copied().unwrap_or(v));
        }
        f.analyze_cfg_and_uses();
    }
}

/// Collect edits across any map of S-IR `Function` or sealed `LirFunction` bodies.
fn collect_edits<F>(
    functions: &FxHashMap<String, F>,
    as_func: impl Fn(&F) -> &Function,
    internal: &HashSet<String>,
    taken: &HashSet<String>,
    excluded: impl Fn(&str) -> bool,
) -> (FxHashMap<String, Edits>, usize) {
    let mut incoming: FxHashMap<&str, Vec<Site<'_>>> = FxHashMap::default();
    for (name, raw) in functions.iter() {
        let f = as_func(raw);
        if internal.contains(name)
            && !taken.contains(name)
            && !excluded(name)
            && candidate(f)
            && f.param_values.iter().any(|&p| f.inst(p).uses == 1)
        {
            incoming.insert(name, Vec::new());
        }
    }
    if incoming.is_empty() {
        return (FxHashMap::default(), 0);
    }
    for (caller, raw) in functions.iter() {
        let f = as_func(raw);
        if !f.inline_asms.is_empty() {
            return (FxHashMap::default(), 0);
        }
        for s in &f.symbols {
            incoming.remove(s.as_str());
        }
        for r in f.data_objects.iter().flat_map(|obj| &obj.relocations) {
            incoming.remove(r.target.as_str());
        }
        if f.callees.is_empty() { continue; }
        for &call in f.blocks.iter().flat_map(|b| &b.insts) {
            let r = f.inst(call);
            if r.op != Opcode::Call || r.is_dead() { continue; }
            let target = f.callees[r.aux as usize].symbol.as_str();
            if let Some(sites) = incoming.get_mut(target) {
                if sites.len() == MAX_SITES {
                    incoming.remove(target);
                } else {
                    sites.push(Site { caller, call });
                }
            }
        }
    }
    let mut edits = FxHashMap::<String, Edits>::default();
    let mut count = 0;
    for (name, sites) in incoming {
        if sites.is_empty() { continue; }
        let callee = as_func(&functions[name]);
        for arg in 0..callee.param_values.len() {
            let Some(param) = formal(callee, arg) else { continue; };
            let Some(args) = sites
                .iter()
                .map(|site| actual(as_func(&functions[site.caller]), site.call, callee, &param))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            edits.entry(name.to_owned()).or_default().formals.push(param);
            for (site, a) in sites.iter().zip(args) {
                edits.entry(site.caller.to_owned()).or_default().actuals.push(a);
            }
            count += 1;
        }
    }
    (edits, count)
}

/// Stage 0 S-IR variant of private argument promotion: runs before inlining/SROA/loops so
/// promoted scalar arguments immediately drive constant propagation, inline cost, and BCE.
/// Returns the list of mutated function symbols so Stage 0 refreshes their summaries.
pub fn run_sir(
    functions: &mut FxHashMap<String, Function>,
    internal: &HashSet<String>,
    taken: &HashSet<String>,
    excluded: impl Fn(&str) -> bool,
) -> Vec<String> {
    let (edits, _) = collect_edits(functions, |f| f, internal, taken, excluded);
    let mut touched = Vec::with_capacity(edits.len());
    for (name, change) in edits {
        if let Some(f) = functions.get_mut(&name) {
            change.apply(f);
            f.bump_cfg_epoch();
            f.bump_mem_epoch();
            f.bump_def_epoch();
            touched.push(name);
        }
    }
    touched
}

/// Collect every caller before mutating any body. A late-discovered
/// reference in an IR symbol table or relocation closes the opportunity.
pub fn run(
    functions: &mut FxHashMap<String, LirFunction>,
    internal: &HashSet<String>,
    taken: &HashSet<String>,
    excluded: impl Fn(&str) -> bool,
) -> Result<usize, VerifyError> {
    let (edits, count) = collect_edits(functions, |f| f, internal, taken, excluded);
    for (name, change) in edits {
        let mut f = functions.remove(&name).unwrap().into_unsealed();
        change.apply(&mut f);
        functions.insert(name, LirFunction::try_seal(f)?);
    }
    Ok(count)
}
