//! Module-level Forge-inspired optimization passes (`ipcp`, `argfacts`, and `fastpath`).

mod argfacts;
mod cold_args;
pub use cold_args::outline as outline_cold_call_args;
mod fastpath;
mod ipcp;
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
    ConstData, Function, JumpTarget, Opcode, RangeU32, Terminator, ValueFact, ValueId,
    decode_cast,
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

pub(super) fn scalar_const_u64(func: &Function, v: ValueId) -> Option<u64> {
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c);
    }
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let Some(ConstData::Scalar(c)) = func.consts.get(rec.aux as usize)
    {
        return Some(*c as u64);
    }
    None
}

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

pub(super) fn for_each_inst_operand(func: &Function, v: ValueId, f: impl FnMut(ValueId)) {
    if func.inst(v).is_dead() {
        return;
    }
    func.for_each_operand(v, f);
}

pub(super) fn for_each_term_operand(func: &Function, term: &Terminator, mut f: impl FnMut(ValueId)) {
    match term {
        Terminator::Goto(t) => {
            for &a in func.edge_arg_slice(t.args) {
                f(a);
            }
        }
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            f(*cond);
            for &a in func.edge_arg_slice(then_target.args) {
                f(a);
            }
            for &a in func.edge_arg_slice(else_target.args) {
                f(a);
            }
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            f(*discriminant);
            for &(_, t) in cases {
                for &a in func.edge_arg_slice(t.args) {
                    f(a);
                }
            }
            for &a in func.edge_arg_slice(otherwise.args) {
                f(a);
            }
        }
        Terminator::Return(Some(v)) => f(*v),
        Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
}

pub(super) fn term_targets(term: &Terminator) -> Vec<JumpTarget> {
    let mut out = Vec::new();
    match term {
        Terminator::Goto(t) => out.push(*t),
        Terminator::Branch {
            then_target,
            else_target,
            ..
        } => {
            out.push(*then_target);
            out.push(*else_target);
        }
        Terminator::Switch {
            cases, otherwise, ..
        } => {
            for &(_, t) in cases {
                out.push(t);
            }
            out.push(*otherwise);
        }
        Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
    out
}

pub(super) fn replace_all_uses(func: &mut Function, from: ValueId, to: ValueId) -> bool {
    let mut changed = false;
    for vi in 0..func.num_insts() {
        let rec = func.insts()[vi];
        if rec.is_dead() {
            continue;
        }
        match rec.op {
            Opcode::Param
            | Opcode::BlockParam
            | Opcode::Const
            | Opcode::SlotAddr
            | Opcode::StorageLive
            | Opcode::StorageDead
            | Opcode::SymbolAddr
            | Opcode::TlsAddr => {}
            Opcode::Copy
            | Opcode::Opaque
            | Opcode::UnaryOp
            | Opcode::Cast
            | Opcode::Field
            | Opcode::Discriminant
            | Opcode::VariantPayload
            | Opcode::SlicePtr
            | Opcode::SliceLen
            | Opcode::FieldAddr
            | Opcode::Load
            | Opcode::Escape
            | Opcode::Assume
            | Opcode::ExtractWord
            | Opcode::VecUnary => {
                if ValueId(rec.a) == from {
                    func.insts_mut()[vi].a = to.0;
                    changed = true;
                }
            }
            Opcode::BinOp
            | Opcode::CheckedBinOp
            | Opcode::UpdateField
            | Opcode::MakeSlice
            | Opcode::IndexAddr
            | Opcode::Store
            | Opcode::BoundsCheck
            | Opcode::HeapAlloc
            | Opcode::PackWords
            | Opcode::VecBinOp => {
                if ValueId(rec.a) == from {
                    func.insts_mut()[vi].a = to.0;
                    changed = true;
                }
                if ValueId(rec.b) == from {
                    func.insts_mut()[vi].b = to.0;
                    changed = true;
                }
            }
            Opcode::Select => {
                if ValueId(rec.aux) == from {
                    func.insts_mut()[vi].aux = to.0;
                    changed = true;
                }
                if ValueId(rec.a) == from {
                    func.insts_mut()[vi].a = to.0;
                    changed = true;
                }
                if ValueId(rec.b) == from {
                    func.insts_mut()[vi].b = to.0;
                    changed = true;
                }
            }
            Opcode::MakeAggregate
            | Opcode::MakeVariant
            | Opcode::Call
            | Opcode::CallIndirect
            | Opcode::InlineAsm
            | Opcode::CopyBytes
            | Opcode::HeapFree
            | Opcode::IntIntrinsic
            | Opcode::FloatIntrinsic
            | Opcode::VecOp3 => {
                let s = rec.a as usize;
                let l = rec.b as usize;
                for raw in &mut func.extra[s..s + l] {
                    if ValueId(*raw) == from {
                        *raw = to.0;
                        changed = true;
                    }
                }
            }
        }
    }
    for bi in 0..func.blocks.len() {
        let mut term = func.blocks[bi].term.clone();
        let rw = |edge_args: &mut [ValueId], range: RangeU32| -> bool {
            let s = range.start as usize;
            let l = range.len as usize;
            let mut hit = false;
            for a in &mut edge_args[s..s + l] {
                if *a == from {
                    *a = to;
                    hit = true;
                }
            }
            hit
        };
        match &mut term {
            Terminator::Goto(t) => changed |= rw(&mut func.edge_args, t.args),
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                if *cond == from {
                    *cond = to;
                    changed = true;
                }
                changed |= rw(&mut func.edge_args, then_target.args);
                changed |= rw(&mut func.edge_args, else_target.args);
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                if *discriminant == from {
                    *discriminant = to;
                    changed = true;
                }
                for (_, t) in cases.iter_mut() {
                    changed |= rw(&mut func.edge_args, t.args);
                }
                changed |= rw(&mut func.edge_args, otherwise.args);
            }
            Terminator::Return(Some(v)) => {
                if *v == from {
                    *v = to;
                    changed = true;
                }
            }
            Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
        func.blocks[bi].term = term;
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

