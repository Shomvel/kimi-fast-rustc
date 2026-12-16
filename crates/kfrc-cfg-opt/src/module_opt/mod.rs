//! Module-level Forge-inspired optimization passes (`ipcp`, `argfacts`, and `fastpath`).

mod argfacts;
mod cold_args;
pub use cold_args::outline as outline_cold_call_args;
mod fastpath;
mod ipcp;
mod promote;
pub use promote::run as promote_private_arguments;
mod repeat_call;
pub use repeat_call::fold as reuse_returned_calls;
#[cfg(test)]
mod tests;

pub use self::argfacts::run_module_argfacts;
pub use self::fastpath::{run_module_fastpath, run_module_fastpath_lir, try_split_fastpath};
pub use self::ipcp::{IpLattice, run_module_ipcp, run_module_ipsccp};

use kfrc_body::fx_hash::{HashMap as FxHashMap, HashSet};
use kfrc_body::{CastKind, TypeOracle};
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, Opcode, ValueId, decode_cast,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IpcpStats {
    pub const_args_propagated: u32,
    pub sym_args_propagated: u32,
    pub sym_returns_propagated: u32,
    pub const_returns_propagated: u32,
    pub pair_words_propagated: u32,
    pub range_facts_propagated: u32,
    pub cha_vtable_sets_discovered: u32,
    pub touched_funcs: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArgFactsStats {
    pub deref_args_upgraded: u32,
    pub noalias_domains_promoted: u32,
    pub touched_funcs: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FastpathStats {
    pub functions_split: u32,
}

pub(super) use crate::util::const_scalar_of as scalar_const_u64;

pub(crate) fn peel_copy_cast(func: &Function, mut v: ValueId) -> ValueId {
    for _ in 0..8 {
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) && func.types.size_align(func.ty(v)).is_some_and(|dst| {
                    func.types
                        .size_align(func.ty(ValueId(rec.a)))
                        .is_some_and(|src| src.size == dst.size)
                }) =>
            {
                v = ValueId(rec.a);
            }
            _ => break,
        }
    }
    v
}

pub(crate) fn symbol_addr_of(func: &Function, v: ValueId) -> Option<(String, i64)> {
    let v = peel_copy_cast(func, v);
    let rec = func.inst(v);
    let (sid, off) = match rec.op {
        Opcode::SymbolAddr => (kfrc_cfg_ir::ir::SymbolId(rec.aux), 0),
        Opcode::Const => match func.consts.get(rec.aux as usize)? {
            ConstData::SymbolAddress { symbol, addend } => (*symbol, *addend),
            _ => return None,
        },
        _ => return None,
    };
    if func.is_weak_extern_symbol(sid) {
        return None;
    }
    Some((func.symbols.get(sid.index())?.clone(), off))
}

/// Track changes only on attached edges; the pool may also contain obsolete arguments.
pub(super) fn replace_all_uses(func: &mut Function, from: ValueId, to: ValueId) -> bool {
    let mut changed = false;
    let mut replace = |v| {
        if v == from {
            changed = true;
            to
        } else {
            v
        }
    };
    for i in 0..func.num_insts() {
        let v = ValueId(i as u32);
        if !func.inst(v).is_dead() {
            func.remap_inst_operands(v, &mut replace);
        }
    }
    for i in 0..func.blocks.len() {
        func.remap_term_operands(BlockId(i as u32), &mut replace);
    }
    changed
}

/// Collect every function symbol whose address is taken inside any IR function body.
pub(super) fn collect_ir_addr_taken(funcs: &FxHashMap<String, Function>) -> HashSet<String> {
    let mut taken = HashSet::default();
    for f in funcs.values() {
        for blk in &f.blocks {
            for &v in &blk.insts {
                let rec = f.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::SymbolAddr => {
                        if let Some(s) = f.symbols.get(rec.aux as usize)
                            && funcs.contains_key(s)
                        {
                            taken.insert(s.clone());
                        }
                    }
                    Opcode::Const => {
                        if let Some(ConstData::SymbolAddress { symbol, .. }) =
                            f.consts.get(rec.aux as usize)
                            && let Some(s) = f.symbols.get(symbol.index())
                            && funcs.contains_key(s)
                        {
                            taken.insert(s.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    taken
}

