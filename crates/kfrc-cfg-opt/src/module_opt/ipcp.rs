//! `ipcp`: Interprocedural Constant & Symbol Propagation across internal functions.

use kfrc_body::fx_hash::{HashMap, HashMap as FxHashMap, HashSet, HashSet as FxHashSet};
use kfrc_body::{PassMode, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{BlockId, ConstData, Function, InstRec, Opcode, Terminator, ValueFact, ValueId};

use super::{
    IpcpStats, collect_ir_addr_taken, peel_copy_cast, replace_all_uses, scalar_const_u64,
    symbol_addr_of,
};

// ============================================================================
// 1. `ipcp`: Interprocedural Constant & Symbol Propagation
// ============================================================================

#[derive(Clone, PartialEq, Eq, Debug)]
enum ArgFact {
    Unseen,
    Const(u64),
    Sym(String, i64),
    Varies,
}

impl ArgFact {
    fn merge(&mut self, incoming: ArgFact) -> bool {
        let next = match (&*self, incoming) {
            (Self::Unseen, a) => a,
            (a, Self::Unseen) => a.clone(),
            (a, b) if *a == b => a.clone(),
            _ => Self::Varies,
        };
        if next != *self {
            *self = next;
            true
        } else {
            false
        }
    }
}

/// Propagate uniform scalar constants and symbol addresses into non-address-taken internal
/// callees, and uniform returned symbol addresses back to callers.
pub fn run_module_ipcp(
    funcs: &mut FxHashMap<String, Function>,
    internal_symbols: &FxHashSet<String>,
    address_taken: &FxHashSet<String>,
) -> IpcpStats {
    let mut stats = IpcpStats::default();
    if funcs.is_empty() {
        return stats;
    }
    let ir_taken = collect_ir_addr_taken(funcs);

    // Build candidate map: `callee_sym -> Vec<ArgFact>`.
    let mut cand: HashMap<String, Vec<ArgFact>> = HashMap::default();
    for (sym, f) in funcs.iter() {
        if !internal_symbols.contains(sym)
            || address_taken.contains(sym)
            || ir_taken.contains(sym)
            || f.abi.c_variadic
            || f.blocks.is_empty()
        {
            continue;
        }
        let states: Vec<ArgFact> = f
            .param_values
            .iter()
            .enumerate()
            .map(|(k, &pv)| {
                let is_direct = f
                    .abi
                    .args
                    .get(k)
                    .is_some_and(|m| matches!(m, PassMode::Direct));
                let sz = f.types.size_align(f.ty(pv)).map_or(0, |sa| sa.size);
                let is_int_or_ptr = matches!(
                    f.types.shape(f.ty(pv)),
                    TypeShape::Int { .. }
                        | TypeShape::Bool
                        | TypeShape::RawPointer { .. }
                        | TypeShape::Reference { .. }
                );
                if is_direct && (1..=8).contains(&sz) && is_int_or_ptr {
                    ArgFact::Unseen
                } else {
                    ArgFact::Varies
                }
            })
            .collect();
        if states.iter().any(|s| *s == ArgFact::Unseen) {
            cand.insert(sym.clone(), states);
        }
    }

    // Track caller->callee parameter forwarding edges for fixpoint propagation.
    let mut forwarded: HashMap<(String, usize), Vec<(String, usize)>> = HashMap::default();

    for (caller_sym, f) in funcs.iter() {
        let track_caller = cand.contains_key(caller_sym);
        for blk in &f.blocks {
            for &v in &blk.insts {
                let rec = f.inst(v);
                if rec.is_dead() || rec.op != Opcode::Call {
                    continue;
                }
                let callee_sym = &f.callees[rec.aux as usize].symbol;
                let Some(st) = cand.get_mut(callee_sym) else {
                    continue;
                };
                let args = f.extra_slice(rec.a, rec.b);
                if args.len() != st.len() {
                    st.fill(ArgFact::Varies);
                    continue;
                }
                for (k, (&raw_arg, state)) in args.iter().zip(st.iter_mut()).enumerate() {
                    if *state == ArgFact::Varies {
                        continue;
                    }
                    let arg = peel_copy_cast(f, ValueId(raw_arg));
                    let fact = if let Some(c) = scalar_const_u64(f, arg) {
                        ArgFact::Const(c)
                    } else if let Some((s, add)) = symbol_addr_of(f, arg) {
                        ArgFact::Sym(s, add)
                    } else if track_caller
                        && f.inst(arg).op == Opcode::Param
                        && (f.inst(arg).aux as usize) < f.param_values.len()
                    {
                        forwarded
                            .entry((caller_sym.clone(), f.inst(arg).aux as usize))
                            .or_default()
                            .push((callee_sym.clone(), k));
                        continue;
                    } else {
                        ArgFact::Varies
                    };
                    state.merge(fact);
                }
            }
        }
    }

    // Worklist fixpoint propagation over forwarded parameters.
    let mut work: Vec<(String, usize)> = forwarded
        .keys()
        .filter(|(s, k)| cand.get(s).is_some_and(|v| v[*k] != ArgFact::Unseen))
        .cloned()
        .collect();
    while let Some(key) = work.pop() {
        let incoming = cand[&key.0][key.1].clone();
        if let Some(dests) = forwarded.get(&key) {
            for dest in dests {
                if let Some(st) = cand.get_mut(&dest.0)
                    && st[dest.1].merge(incoming.clone())
                    && forwarded.contains_key(dest)
                {
                    work.push(dest.clone());
                }
            }
        }
    }

    // Compute uniform returned symbol addresses across all functions in module.
    let mut ret_syms: HashMap<String, (String, i64)> = HashMap::default();
    for (sym, f) in funcs.iter() {
        let mut agreed: Option<(String, i64)> = None;
        let mut ok = true;
        for blk in &f.blocks {
            if let Terminator::Return(Some(rv)) = blk.term {
                let Some(pair) = symbol_addr_of(f, rv) else {
                    ok = false;
                    break;
                };
                if let Some(prev) = &agreed {
                    if *prev != pair {
                        ok = false;
                        break;
                    }
                } else {
                    agreed = Some(pair);
                }
            }
        }
        if ok
            && let Some(pair) = agreed
        {
            ret_syms.insert(sym.clone(), pair);
        }
    }

    // Rewrite callees with propagated constant/symbol params.
    let mut touched_set: HashSet<String> = HashSet::default();
    for (sym, states) in cand {
        let Some(f) = funcs.get_mut(&sym) else {
            continue;
        };
        let mut changed = false;
        for (k, fact) in states.into_iter().enumerate() {
            let pv = f.param_values[k];
            let pty = f.ty(pv);
            match fact {
                ArgFact::Const(c) => {
                    // Only propagate scalar constants to non-pointer integer/bool params.
                    if f.scalar_int_info(pty).is_none() {
                        continue;
                    }
                    let cid = f.add_const(ConstData::Scalar(u128::from(c)));
                    let cv = f.alloc_inst(
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        pty,
                        ValueFact::Const(c),
                    );
                    if replace_all_uses(f, pv, cv) {
                        f.blocks[0].insts.insert(0, cv);
                        stats.const_args_propagated += 1;
                        changed = true;
                    } else {
                        f.insts_mut()[cv.index()].mark_dead();
                    }
                }
                ArgFact::Sym(target_sym, addend) => {
                    let sid = f.intern_symbol(&target_sym);
                    let sv = if addend == 0 {
                        f.alloc_inst(
                            InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sid.0, 0, 0),
                            pty,
                            ValueFact::NonNull,
                        )
                    } else {
                        let cid = f.add_const(ConstData::SymbolAddress {
                            symbol: sid,
                            addend,
                        });
                        f.alloc_inst(
                            InstRec::new(Opcode::Const, AliasDomain::READONLY_CONST, cid.0, 0, 0),
                            pty,
                            ValueFact::NonNull,
                        )
                    };
                    if replace_all_uses(f, pv, sv) {
                        f.blocks[0].insts.insert(0, sv);
                        stats.sym_args_propagated += 1;
                        changed = true;
                    } else {
                        f.insts_mut()[sv.index()].mark_dead();
                    }
                }
                ArgFact::Unseen | ArgFact::Varies => {}
            }
        }
        if changed {
            f.recompute_uses();
            touched_set.insert(sym);
        }
    }

    // Rewrite callers of uniform-return-symbol functions (keeping the call for side effects,
    // replacing uses of its return value with the known symbol address!).
    if !ret_syms.is_empty() {
        let syms: Vec<String> = funcs.keys().cloned().collect();
        for caller_sym in syms {
            let Some(f) = funcs.get_mut(&caller_sym) else {
                continue;
            };
            let mut sites: Vec<(BlockId, ValueId, String, i64)> = Vec::new();
            for (bi, blk) in f.blocks.iter().enumerate() {
                for &v in &blk.insts {
                    let rec = f.inst(v);
                    if rec.is_dead() || rec.op != Opcode::Call {
                        continue;
                    }
                    let callee = &f.callees[rec.aux as usize].symbol;
                    if let Some((rsym, radd)) = ret_syms.get(callee) {
                        sites.push((BlockId(bi as u32), v, rsym.clone(), *radd));
                    }
                }
            }
            let mut changed = false;
            for (bb, call_v, rsym, radd) in sites {
                let ty = f.ty(call_v);
                let sz = f.types.size_align(ty).map_or(0, |sa| sa.size);
                if sz != 8 {
                    continue;
                }
                let sid = f.intern_symbol(&rsym);
                let sv = if radd == 0 {
                    f.alloc_inst(
                        InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sid.0, 0, 0),
                        ty,
                        ValueFact::NonNull,
                    )
                } else {
                    let cid = f.add_const(ConstData::SymbolAddress {
                        symbol: sid,
                        addend: radd,
                    });
                    f.alloc_inst(
                        InstRec::new(Opcode::Const, AliasDomain::READONLY_CONST, cid.0, 0, 0),
                        ty,
                        ValueFact::NonNull,
                    )
                };
                if replace_all_uses(f, call_v, sv) {
                    if let Some(pos) = f.blocks[bb.index()].insts.iter().position(|&x| x == call_v)
                    {
                        f.blocks[bb.index()].insts.insert(pos + 1, sv);
                    }
                    stats.sym_returns_propagated += 1;
                    changed = true;
                } else {
                    f.insts_mut()[sv.index()].mark_dead();
                }
            }
            if changed {
                f.recompute_uses();
                touched_set.insert(caller_sym);
            }
        }
    }

    stats.touched_funcs = touched_set.into_iter().collect();
    stats
}

