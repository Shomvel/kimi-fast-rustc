//! Module-level Forge-inspired optimization passes (`ipcp`, `argfacts`, and `fastpath`).
//!
//! Adapted for `kfrc-cfg-ir` from `0xtlt/forge` (`forge-opt/src/{ipcp,argfacts,fastpath}.rs`,
//! MIT OR Apache-2.0):
//!
//! 1. `run_module_ipcp`: Interprocedural constant & symbol-address argument/return propagation
//!    across non-address-taken internal functions, exposing cross-function vtable devirtualization
//!    and constant specialization before final per-function optimization.
//! 2. `run_module_argfacts`: Propagates private non-escaping caller stack-slot facts into
//!    non-capturing internal callees — upgrading `Function::deref_args` and promoting derived
//!    `SHARED_UNKNOWN` loads/stores to fresh `AliasDomain::unique(...)` domains!
//! 3. `run_fastpath_split`: Splits L-IR functions with a call-free, slot-free fast return path
//!    and a single slow calling region into a 100% frameless leaf fast path + sibling tail-call
//!    to an internal hidden `<sym>.slow` helper!

use kfrc_body::fx_hash::{HashMap, HashSet};

use kfrc_body::fx_hash::{HashMap as FxHashMap, HashSet as FxHashSet};
use kfrc_body::{BinaryOp, CastKind, FunctionAbi, PassMode, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    Terminator, ValueFact, ValueId, decode_binop, decode_cast,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IpcpStats {
    pub const_args_propagated: u32,
    pub sym_args_propagated: u32,
    pub sym_returns_propagated: u32,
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

fn scalar_const_u64(func: &Function, v: ValueId) -> Option<u64> {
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

fn peel_copy_cast(func: &Function, mut v: ValueId) -> ValueId {
    for _ in 0..8 {
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                v = ValueId(rec.a);
            }
            _ => break,
        }
    }
    v
}

fn symbol_addr_of(func: &Function, v: ValueId) -> Option<(String, i64)> {
    let v = peel_copy_cast(func, v);
    let rec = func.inst(v);
    match rec.op {
        Opcode::SymbolAddr => Some((func.symbols.get(rec.aux as usize)?.clone(), 0)),
        Opcode::Const => {
            if let Some(ConstData::SymbolAddress { symbol, addend }) =
                func.consts.get(rec.aux as usize)
            {
                Some((func.symbols.get(symbol.index())?.clone(), *addend))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn for_each_inst_operand(func: &Function, v: ValueId, f: impl FnMut(ValueId)) {
    if func.inst(v).is_dead() {
        return;
    }
    func.for_each_operand(v, f);
}

fn for_each_term_operand(func: &Function, term: &Terminator, mut f: impl FnMut(ValueId)) {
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

fn term_targets(term: &Terminator) -> Vec<JumpTarget> {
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

fn replace_all_uses(func: &mut Function, from: ValueId, to: ValueId) -> bool {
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
fn collect_ir_addr_taken(funcs: &FxHashMap<String, Function>) -> HashSet<String> {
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

// ============================================================================
// 2. `argfacts`: Non-escaping caller stack-slot `deref_args` + `noalias`
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SlotArgState {
    Unseen,
    Slot(u32),
    Varies,
}

/// Check if `func` may capture pointer `p` (store it as a value, pass it to a call, return it).
fn captures_param(func: &Function, p: ValueId) -> bool {
    let mut derived: HashSet<ValueId> = HashSet::default();
    derived.insert(p);
    for _ in 0..16 {
        let mut grew = false;
        for blk in &func.blocks {
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let mut uses = false;
                for_each_inst_operand(func, v, |op| {
                    if derived.contains(&op) {
                        uses = true;
                    }
                });
                if !uses {
                    continue;
                }
                match rec.op {
                    Opcode::Load => {}
                    Opcode::Store => {
                        if derived.contains(&ValueId(rec.b)) {
                            return true;
                        }
                    }
                    Opcode::Copy
                    | Opcode::Cast
                    | Opcode::FieldAddr
                    | Opcode::IndexAddr
                    | Opcode::Select => {
                        grew |= derived.insert(v);
                    }
                    Opcode::BinOp => {
                        let bop = decode_binop(rec.aux);
                        match bop {
                            BinaryOp::Eq
                            | BinaryOp::Ne
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge => {}
                            BinaryOp::Add
                            | BinaryOp::AddUnchecked
                            | BinaryOp::Sub
                            | BinaryOp::SubUnchecked
                            | BinaryOp::Offset => {
                                grew |= derived.insert(v);
                            }
                            _ => return true,
                        }
                    }
                    _ => return true,
                }
            }
            // Propagate through block-argument edges; returning `derived` escapes!
            match &blk.term {
                Terminator::Return(Some(rv)) if derived.contains(rv) => return true,
                _ => {
                    for jt in term_targets(&blk.term) {
                        for (&arg, &bp) in func
                            .edge_arg_slice(jt.args)
                            .iter()
                            .zip(func.blocks[jt.block.index()].params.iter())
                        {
                            if derived.contains(&arg) {
                                grew |= derived.insert(bp);
                            }
                        }
                    }
                }
            }
        }
        if !grew {
            return false;
        }
    }
    true
}

/// Decompose a value into `(slot_index, non_negative_byte_offset)` if it points directly into a slot.
fn slot_offset_of(func: &Function, mut v: ValueId) -> Option<(usize, u32)> {
    let mut off = 0u64;
    for _ in 0..8 {
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                v = ValueId(rec.a);
            }
            Opcode::FieldAddr => {
                off = off.checked_add(u64::from(rec.aux))?;
                v = ValueId(rec.a);
            }
            Opcode::SlotAddr => {
                return Some((rec.aux as usize, u32::try_from(off).ok()?));
            }
            _ => return None,
        }
    }
    None
}

/// Check which stack slots in `caller` stay completely private (never stored as values, never
/// returned, never passed to any call other than a nocapture candidate parameter).
fn private_caller_slots(
    caller: &Function,
    nocapture: &HashMap<String, Vec<bool>>,
) -> Vec<bool> {
    let n_slots = caller.slots.len();
    if n_slots == 0 {
        return Vec::new();
    }
    let mut escaped = vec![false; n_slots];
    for (si, s) in caller.slots.iter().enumerate() {
        if s.is_indirect_ret {
            escaped[si] = true;
        }
    }

    let mut val_slot: Vec<Option<usize>> = vec![None; caller.num_insts()];
    for _ in 0..8 {
        let mut changed = false;
        for blk in &caller.blocks {
            for &v in &blk.insts {
                let rec = caller.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let s = match rec.op {
                    Opcode::SlotAddr => Some(rec.aux as usize),
                    Opcode::Copy | Opcode::Cast | Opcode::FieldAddr | Opcode::IndexAddr => {
                        val_slot[rec.a as usize]
                    }
                    Opcode::BinOp
                        if matches!(
                            decode_binop(rec.aux),
                            BinaryOp::Add
                                | BinaryOp::AddUnchecked
                                | BinaryOp::Sub
                                | BinaryOp::SubUnchecked
                                | BinaryOp::Offset
                        ) =>
                    {
                        val_slot[rec.a as usize].or(val_slot[rec.b as usize])
                    }
                    _ => None,
                };
                if s.is_some() && val_slot[v.index()] != s {
                    val_slot[v.index()] = s;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    for blk in &caller.blocks {
        for &v in &blk.insts {
            let rec = caller.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Load => {}
                Opcode::Store => {
                    if let Some(si) = val_slot[rec.b as usize] {
                        escaped[si] = true;
                    }
                }
                Opcode::Call => {
                    let callee = &caller.callees[rec.aux as usize].symbol;
                    let nc = nocapture.get(callee);
                    let args = caller.extra_slice(rec.a, rec.b);
                    // If the same private slot is passed to TWO arguments of the same call,
                    // it aliases within that call -> mark escaped!
                    let mut seen_slots: Vec<usize> = Vec::new();
                    for (k, &raw) in args.iter().enumerate() {
                        if let Some(si) = val_slot[raw as usize] {
                            let ok_nc = nc.and_then(|v| v.get(k).copied()).unwrap_or(false);
                            if !ok_nc || seen_slots.contains(&si) {
                                escaped[si] = true;
                            } else {
                                seen_slots.push(si);
                            }
                        }
                    }
                }
                Opcode::Copy
                | Opcode::Cast
                | Opcode::FieldAddr
                | Opcode::IndexAddr
                | Opcode::BinOp => {}
                _ => {
                    for_each_inst_operand(caller, v, |op| {
                        if let Some(si) = val_slot[op.index()] {
                            escaped[si] = true;
                        }
                    });
                }
            }
        }
        for_each_term_operand(caller, &blk.term, |op| {
            if let Some(si) = val_slot[op.index()] {
                escaped[si] = true;
            }
        });
    }

    escaped.into_iter().map(|e| !e).collect()
}

/// Propagate private caller stack-slot `deref_args` + `noalias` (`AliasDomain::unique`) into
/// non-capturing internal callees.
pub fn run_module_argfacts(
    funcs: &mut FxHashMap<String, Function>,
    internal_symbols: &FxHashSet<String>,
    address_taken: &FxHashSet<String>,
) -> ArgFactsStats {
    let mut stats = ArgFactsStats::default();
    if funcs.is_empty() {
        return stats;
    }
    let ir_taken = collect_ir_addr_taken(funcs);

    let mut cand: HashMap<String, Vec<SlotArgState>> = HashMap::default();
    let mut nocapture: HashMap<String, Vec<bool>> = HashMap::default();

    for (sym, f) in funcs.iter() {
        if !internal_symbols.contains(sym)
            || address_taken.contains(sym)
            || ir_taken.contains(sym)
            || f.abi.c_variadic
            || f.blocks.is_empty()
        {
            continue;
        }
        let mut st = Vec::with_capacity(f.param_values.len());
        let mut nc = Vec::with_capacity(f.param_values.len());
        for (k, &pv) in f.param_values.iter().enumerate() {
            let is_ptr = matches!(
                f.types.shape(f.ty(pv)),
                TypeShape::RawPointer { .. } | TypeShape::Reference { .. }
            );
            let plain = f
                .abi
                .args
                .get(k)
                .is_some_and(|m| matches!(m, PassMode::Direct | PassMode::Indirect { .. }));
            if is_ptr && plain && !captures_param(f, pv) {
                st.push(SlotArgState::Unseen);
                nc.push(true);
            } else {
                st.push(SlotArgState::Varies);
                nc.push(false);
            }
        }
        if st.iter().any(|s| *s == SlotArgState::Unseen) {
            cand.insert(sym.clone(), st);
            nocapture.insert(sym.clone(), nc);
        }
    }
    if cand.is_empty() {
        return stats;
    }

    // Scan every caller in module.
    for caller in funcs.values() {
        let priv_slots = private_caller_slots(caller, &nocapture);
        for blk in &caller.blocks {
            for &v in &blk.insts {
                let rec = caller.inst(v);
                if rec.is_dead() || rec.op != Opcode::Call {
                    continue;
                }
                let callee = &caller.callees[rec.aux as usize].symbol;
                let Some(st) = cand.get_mut(callee) else {
                    continue;
                };
                let args = caller.extra_slice(rec.a, rec.b);
                if args.len() != st.len() {
                    st.fill(SlotArgState::Varies);
                    continue;
                }
                for (&raw, state) in args.iter().zip(st.iter_mut()) {
                    if *state == SlotArgState::Varies {
                        continue;
                    }
                    let next = if let Some((si, off)) = slot_offset_of(caller, ValueId(raw))
                        && priv_slots.get(si).copied().unwrap_or(false)
                        && off <= caller.slots[si].size
                    {
                        SlotArgState::Slot(caller.slots[si].size - off)
                    } else {
                        SlotArgState::Varies
                    };
                    *state = match (*state, next) {
                        (SlotArgState::Unseen, x) => x,
                        (SlotArgState::Slot(a), SlotArgState::Slot(b)) => SlotArgState::Slot(a.min(b)),
                        _ => SlotArgState::Varies,
                    };
                }
            }
        }
    }

    // Apply upgraded `deref_args` + promote derived `SHARED_UNKNOWN` loads/stores to fresh `Unique`!
    let mut touched_set: HashSet<String> = HashSet::default();
    for (sym, st) in cand {
        let Some(f) = funcs.get_mut(&sym) else {
            continue;
        };
        if f.deref_args.len() < f.param_values.len() {
            f.deref_args.resize(f.param_values.len(), 0);
        }
        // Find max existing `unique_index` used anywhere in `f`.
        let mut next_uid = 0u32;
        for rec in f.insts() {
            if !rec.is_dead()
                && let Some(u) = rec.alias.unique_index()
            {
                next_uid = next_uid.max(u32::from(u) + 1);
            }
        }

        let mut changed = false;
        for (k, state) in st.into_iter().enumerate() {
            let SlotArgState::Slot(bytes) = state else {
                continue;
            };
            if bytes > f.deref_args[k] {
                f.deref_args[k] = bytes;
                stats.deref_args_upgraded += 1;
                changed = true;
            }
            if next_uid < AliasDomain::MAX_TRACKED_UNIQUES {
                let dom = AliasDomain::unique(next_uid);
                let mut derived: HashSet<ValueId> = HashSet::default();
                derived.insert(f.param_values[k]);
                for _ in 0..8 {
                    let prev = derived.len();
                    for blk in &f.blocks {
                        for &v in &blk.insts {
                            let r = f.inst(v);
                            if r.is_dead() {
                                continue;
                            }
                            if matches!(
                                r.op,
                                Opcode::Copy
                                    | Opcode::Cast
                                    | Opcode::FieldAddr
                                    | Opcode::IndexAddr
                            ) && derived.contains(&ValueId(r.a))
                            {
                                derived.insert(v);
                            }
                        }
                    }
                    if derived.len() == prev {
                        break;
                    }
                }
                let mut promoted = 0u32;
                for blk in &f.blocks {
                    for &v in &blk.insts {
                        let r = f.inst(v);
                        if !r.is_dead()
                            && matches!(r.op, Opcode::Load | Opcode::Store)
                            && r.alias == AliasDomain::SHARED_UNKNOWN
                            && derived.contains(&ValueId(r.a))
                        {
                            f.inst_table.get_mut(v).alias = dom;
                            promoted += 1;
                        }
                    }
                }
                if promoted > 0 {
                    next_uid += 1;
                    stats.noalias_domains_promoted += promoted;
                    changed = true;
                }
            }
        }
        if changed {
            f.analyze_cfg_and_escapes();
            touched_set.insert(sym);
        }
    }

    stats.touched_funcs = touched_set.into_iter().collect();
    stats
}

// ============================================================================
// 3. `fastpath`: Frameless Leaf Fastpath + Sibling Tail-Call `.slow` Split
// ============================================================================

fn needs_frame_inst(func: &Function, v: ValueId, r: InstRec) -> bool {
    if func.vec_width_bits(func.ty(v)).is_some_and(|b| b >= 256) {
        return true;
    }
    match r.op {
        Opcode::Call => func
            .callees
            .get(r.aux as usize)
            .is_none_or(|c| c.atomic_kind.is_none()),
        Opcode::CallIndirect
        | Opcode::CopyBytes
        | Opcode::HeapAlloc
        | Opcode::HeapFree
        | Opcode::TlsAddr
        | Opcode::SlotAddr => true,
        _ => false,
    }
}

fn is_real_call_inst(func: &Function, r: InstRec) -> bool {
    match r.op {
        Opcode::Call => func
            .callees
            .get(r.aux as usize)
            .is_none_or(|c| c.atomic_kind.is_none()),
        Opcode::CallIndirect => true,
        _ => false,
    }
}

fn is_remat_op(op: Opcode) -> bool {
    matches!(op, Opcode::Const | Opcode::SymbolAddr)
}

/// Classify a live-in / block-param type into SysV GPR PassMode + GPR register count.
fn classify_sysv_gpr_arg(func: &Function, ty: kfrc_body::TyId) -> Option<(PassMode, usize)> {
    let sa = func.types.size_align(ty)?;
    if matches!(func.types.shape(ty), TypeShape::Float { .. })
        || func.vec_width_bits(ty).is_some()
        || func.types.semantic().is_vector(ty)
    {
        return None;
    }
    if (1..=8).contains(&sa.size) {
        Some((PassMode::Direct, 1))
    } else if sa.size == 16 {
        // 16B scalar pair (`&str`, `&[T]`, `Option<u64>`, `(usize, bool)`): 2 GPRs in SysV.
        Some((PassMode::Pair, 2))
    } else {
        None
    }
}

/// Attempt to split a single L-IR function into a frameless leaf fastpath (mutated in place)
/// and an internal hidden `<sym>.slow` helper (returned as `Some(slow_fn)`).
///
/// Supports:
/// - Slow-only stack slots (`func.slots` moved into `f.slow` and cleared from `f` when `kept`
///   uses zero `SlotAddr`s, turning `f` into a 100% frameless leaf function!)
/// - Compiler-synthesized inline atomic ops (`atomic_kind.is_some()`) on the fast path
/// - Up to 3 slow-path entry targets (with a compact `u8` selector dispatched in `f.slow`)
/// - 1..8B scalars/pointers and 16B `PassMode::Pair` live-ins (`<= 6` SysV GPRs total)
/// - `sret`/`Indirect` returns (where `sret` is already a regular pointer param in L-IR)
/// - Cold diverging `Trap` slow paths (lowered to bare `jmp f.slow` with zero `push`/`ud2`)
pub fn try_split_fastpath(func: &mut Function) -> Option<Function> {
    if !matches!(func.calling_conv, CallingConv::SysV)
        || func.abi.c_variadic
        || func.blocks.len() < 3
    {
        return None;
    }

    let rpo = func.compute_rpo();
    let n = func.blocks.len();
    let mut reachable = vec![false; n];
    for &b in &rpo {
        reachable[b.index()] = true;
    }

    // 1. Identify `no_frame` reachable blocks (no real calls, slots, copies, heap, TLS, SimdWide).
    let mut no_frame = vec![false; n];
    let mut any_frame_op = false;
    for &b in &rpo {
        let mut block_needs_frame = false;
        for &v in &func.blocks[b.index()].insts {
            let r = func.inst(v);
            if r.is_dead() {
                continue;
            }
            if needs_frame_inst(func, v, r) {
                block_needs_frame = true;
                any_frame_op = true;
            }
        }
        no_frame[b.index()] = !block_needs_frame;
    }
    // If the function already needs no frame anywhere or entry itself needs a frame, nothing to split.
    if !any_frame_op || !no_frame[0] {
        return None;
    }

    // 2. Compute `kept`: blocks in `no_frame` that can reach a `Return` through `no_frame` blocks.
    let mut preds_in_nf: Vec<Vec<BlockId>> = vec![Vec::new(); n];
    let mut kept = vec![false; n];
    let mut stack: Vec<BlockId> = Vec::new();
    for &b in &rpo {
        if !no_frame[b.index()] {
            continue;
        }
        if matches!(func.blocks[b.index()].term, Terminator::Return(_)) {
            kept[b.index()] = true;
            stack.push(b);
        }
        for t in term_targets(&func.blocks[b.index()].term) {
            if no_frame[t.block.index()] {
                preds_in_nf[t.block.index()].push(b);
            }
        }
    }
    while let Some(b) = stack.pop() {
        for &p in &preds_in_nf[b.index()] {
            if !kept[p.index()] {
                kept[p.index()] = true;
                stack.push(p);
            }
        }
    }
    if !kept[0] {
        return None;
    }

    // 3. Find `targets`: blocks outside `kept` entered directly from `kept`.
    let mut targets: Vec<BlockId> = Vec::new();
    for &b in &rpo {
        if !kept[b.index()] {
            continue;
        }
        for t in term_targets(&func.blocks[b.index()].term) {
            if !kept[t.block.index()] && !targets.contains(&t.block) {
                targets.push(t.block);
            }
        }
    }
    // Allow 1..=3 slow-path entries (`MAX_SHARED == 0`, zero code bloat!).
    if targets.is_empty() || targets.len() > 3 {
        return None;
    }
    // Multi-target split requires parameterless targets (clean selector dispatch).
    if targets.len() > 1 && targets.iter().any(|&t| !func.blocks[t.index()].params.is_empty()) {
        return None;
    }

    // 4. Compute `rest`: all blocks reachable from `targets`. Ensure `rest` never re-enters `kept`
    //    except possibly a trivial 0-inst `Return` merge block (duplicating a bare `ret` into
    //    `f.slow` costs 0 instructions!) and contains at least one real call or stack slot use.
    let is_trivial_ret = |b: BlockId| -> bool {
        let blk = &func.blocks[b.index()];
        blk.insts.iter().all(|&v| func.inst(v).is_dead())
            && matches!(blk.term, Terminator::Return(_))
    };
    let mut rest = vec![false; n];
    let mut rest_order: Vec<BlockId> = Vec::new();
    let mut rstack: Vec<BlockId> = targets.iter().rev().copied().collect();
    for &t in &targets {
        rest[t.index()] = true;
    }
    while let Some(b) = rstack.pop() {
        rest_order.push(b);
        for t in term_targets(&func.blocks[b.index()].term) {
            if kept[t.block.index()] && !is_trivial_ret(t.block) {
                // Slow path loops back into non-trivial fast path -> skip (`MAX_SHARED == 0`).
                return None;
            }
            if !rest[t.block.index()] {
                rest[t.block.index()] = true;
                rstack.push(t.block);
            }
        }
    }
    let rest_has_frame_work = rest_order.iter().any(|&b| {
        func.blocks[b.index()].insts.iter().any(|&v| {
            let r = func.inst(v);
            !r.is_dead() && (is_real_call_inst(func, r) || r.op == Opcode::SlotAddr)
        })
    });
    if !rest_has_frame_work {
        return None;
    }

    // Ensure no `rest` target is jumped to from another block inside `rest` when `targets.len() == 1`
    // with block params (since single-target entry params become `slow.param_values`).
    if targets.len() == 1 && !func.blocks[targets[0].index()].params.is_empty() {
        let t0 = targets[0];
        let back_to_t0 = rest_order
            .iter()
            .any(|&b| term_targets(&func.blocks[b.index()].term).iter().any(|jt| jt.block == t0));
        if back_to_t0 {
            return None;
        }
    }

    // Order `targets[0]` first when single-target so it becomes `bb0` of `f.slow`.
    if targets.len() == 1 {
        let t0 = targets[0];
        rest_order.retain(|&b| b != t0);
        rest_order.insert(0, t0);
    }

    // 5. Find values defined outside `rest` that are used inside `rest`.
    let mut def_in_rest: HashSet<ValueId> = HashSet::default();
    for &b in &rest_order {
        for &p in &func.blocks[b.index()].params {
            def_in_rest.insert(p);
        }
        for &v in &func.blocks[b.index()].insts {
            def_in_rest.insert(v);
        }
    }

    // Map every value defined in `kept` to its defining block so we can verify dominance for multi-target.
    let mut def_bb: HashMap<ValueId, BlockId> = HashMap::default();
    for &b in &rpo {
        for &p in &func.blocks[b.index()].params {
            def_bb.insert(p, b);
        }
        for &v in &func.blocks[b.index()].insts {
            def_bb.insert(v, b);
        }
    }

    let mut live_in: Vec<ValueId> = Vec::new();
    let mut remat_vals: Vec<ValueId> = Vec::new();
    for &b in &rest_order {
        for &v in &func.blocks[b.index()].insts {
            for_each_inst_operand(func, v, |op| {
                if !def_in_rest.contains(&op) {
                    if is_remat_op(func.inst(op).op) {
                        if !remat_vals.contains(&op) {
                            remat_vals.push(op);
                        }
                    } else if !live_in.contains(&op) {
                        live_in.push(op);
                    }
                }
            });
        }
        for_each_term_operand(func, &func.blocks[b.index()].term, |op| {
            if !def_in_rest.contains(&op) {
                if is_remat_op(func.inst(op).op) {
                    if !remat_vals.contains(&op) {
                        remat_vals.push(op);
                    }
                } else if !live_in.contains(&op) {
                    live_in.push(op);
                }
            }
        });
    }

    // Verify dominance of every `live_in` over ALL slow targets (trivially true for `Opcode::Param`,
    // checked via DomTree for instructions/block params defined in `kept`).
    let dom = kfrc_cfg_ir::ir::DomTree::build(func);
    for &lv in &live_in {
        if func.inst(lv).op == Opcode::Param {
            continue;
        }
        let Some(&db) = def_bb.get(&lv) else {
            return None;
        };
        if !targets.iter().all(|&t| dom.dominates(db, t)) {
            return None;
        }
    }

    // Compute SysV GPR argument modes and verify total GPR count <= 6 (guaranteed sibling TCO!).
    let needs_selector = targets.len() > 1;
    let target_params: Vec<ValueId> = if needs_selector {
        Vec::new()
    } else {
        func.blocks[targets[0].index()].params.clone()
    };
    let mut slow_arg_modes: Vec<PassMode> = Vec::new();
    let mut total_gprs = 0usize;
    if needs_selector {
        slow_arg_modes.push(PassMode::Direct);
        total_gprs += 1;
    }
    for &lv in &live_in {
        let (mode, regs) = classify_sysv_gpr_arg(func, func.ty(lv))?;
        slow_arg_modes.push(mode);
        total_gprs += regs;
    }
    for &tp in &target_params {
        let (mode, regs) = classify_sysv_gpr_arg(func, func.ty(tp))?;
        slow_arg_modes.push(mode);
        total_gprs += regs;
    }
    if total_gprs > 6 {
        return None;
    }

    // Check whether `rest` ever returns a value (`Return(Some)`), returns unit (`Return(None)`),
    // or only diverges (`Trap`/`Unreachable`).
    let rest_returns_some = rest_order
        .iter()
        .any(|&b| matches!(func.blocks[b.index()].term, Terminator::Return(Some(_))));
    let rest_returns_any = rest_order
        .iter()
        .any(|&b| matches!(func.blocks[b.index()].term, Terminator::Return(_)));
    let slow_ret_mode = if rest_returns_some {
        func.abi.ret.clone()
    } else {
        PassMode::Ignore
    };
    if matches!(slow_ret_mode, PassMode::Indirect { .. }) {
        return None;
    }

    let slow_sym = format!("{}.slow", func.symbol);
    let slow_abi = FunctionAbi {
        args: slow_arg_modes,
        ret: slow_ret_mode.clone(),
        c_variadic: false,
    };

    // 6. Construct `f.slow`!
    let mut slow = Function::new(
        slow_sym.clone(),
        slow_abi.clone(),
        func.return_ty,
        func.types.clone(),
    );
    slow.calling_conv = CallingConv::SysV;
    slow.consts = func.consts.clone();
    slow.slots = func.slots.clone();
    slow.callees = func.callees.clone();
    slow.indirect_abis = func.indirect_abis.clone();
    slow.intrinsics = func.intrinsics.clone();
    slow.symbols = func.symbols.clone();
    slow.data_objects = func.data_objects.clone();
    slow.target_features = func.target_features.clone();

    slow.inline_asms = func.inline_asms.clone();
    let u8_ty = slow.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W8,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );
    let mut vmap: HashMap<ValueId, ValueId> = HashMap::default();
    let sel_param = if needs_selector {
        let p = slow.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
            u8_ty,
            ValueFact::UnsignedRange {
                min: 0,
                max: (targets.len() - 1) as u64,
            },
        );
        slow.param_values.push(p);
        slow.param_tys.push(u8_ty);
        Some(p)
    } else {
        None
    };
    for &lv in &live_in {
        let idx = slow.param_values.len() as u32;
        let p = slow.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            func.ty(lv),
            func.fact(lv),
        );
        slow.param_values.push(p);
        slow.param_tys.push(func.ty(lv));
        vmap.insert(lv, p);
    }
    for &tp in &target_params {
        let idx = slow.param_values.len() as u32;
        let p = slow.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            func.ty(tp),
            func.fact(tp),
        );
        slow.param_values.push(p);
        slow.param_tys.push(func.ty(tp));
        vmap.insert(tp, p);
    }

    // If multi-target, `slow` gets a dispatch `bb0` before the cloned `rest_order` blocks.
    let dispatch_bb = if needs_selector {
        Some(slow.new_block())
    } else {
        None
    };

    let mut bmap: HashMap<BlockId, BlockId> = HashMap::default();
    for (idx, &old_b) in rest_order.iter().enumerate() {
        let nb = slow.new_block();
        slow.blocks[nb.index()].loop_depth = func.blocks[old_b.index()].loop_depth;
        slow.blocks[nb.index()].is_cold = func.blocks[old_b.index()].is_cold;
        bmap.insert(old_b, nb);
        // Single-target `idx == 0` gets its params from `slow.param_values`, not block params.
        if needs_selector || idx > 0 {
            for &op in &func.blocks[old_b.index()].params {
                let np = slow.add_block_param(nb, func.ty(op));
                vmap.insert(op, np);
            }
        }
    }

    // Rematerialize `Const` / `SymbolAddr` at top of `slow` entry block 0.
    for &rv in &remat_vals {
        let rec = func.inst(rv);
        let nv = slow.append_inst(BlockId(0), rec, func.ty(rv), func.fact(rv));
        vmap.insert(rv, nv);
    }

    if let (Some(dbb), Some(sel_p)) = (dispatch_bb, sel_param) {
        let mut cases = Vec::with_capacity(targets.len() - 1);
        for (k, &t) in targets.iter().take(targets.len() - 1).enumerate() {
            cases.push((
                k as u64,
                JumpTarget {
                    block: bmap[&t],
                    args: RangeU32::EMPTY,
                },
            ));
        }
        let last_t = *targets.last().unwrap();
        slow.blocks[dbb.index()].term = Terminator::Switch {
            discriminant: sel_p,
            cases,
            otherwise: JumpTarget {
                block: bmap[&last_t],
                args: RangeU32::EMPTY,
            },
        };
    }

    let mv = |v: ValueId, vmap: &HashMap<ValueId, ValueId>| vmap.get(&v).copied().unwrap_or(v);
    for &old_b in &rest_order {
        let nb = bmap[&old_b];
        for &v in &func.blocks[old_b.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            let nrec = match rec.op {
                Opcode::Param
                | Opcode::BlockParam
                | Opcode::Const
                | Opcode::SlotAddr
                | Opcode::StorageLive
                | Opcode::StorageDead
                | Opcode::SymbolAddr
                | Opcode::TlsAddr => rec,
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
                | Opcode::VecUnary => InstRec {
                    a: mv(ValueId(rec.a), &vmap).0,
                    ..rec
                },
                Opcode::BinOp
                | Opcode::CheckedBinOp
                | Opcode::UpdateField
                | Opcode::MakeSlice
                | Opcode::IndexAddr
                | Opcode::Store
                | Opcode::BoundsCheck
                | Opcode::HeapAlloc
                | Opcode::PackWords
                | Opcode::VecBinOp => InstRec {
                    a: mv(ValueId(rec.a), &vmap).0,
                    b: mv(ValueId(rec.b), &vmap).0,
                    ..rec
                },
                Opcode::Select => InstRec {
                    aux: mv(ValueId(rec.aux), &vmap).0,
                    a: mv(ValueId(rec.a), &vmap).0,
                    b: mv(ValueId(rec.b), &vmap).0,
                    ..rec
                },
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
                    let mapped: Vec<u32> = func
                        .extra_slice(rec.a, rec.b)
                        .iter()
                        .map(|&raw| mv(ValueId(raw), &vmap).0)
                        .collect();
                    let (es, el) = slow.push_extra(&mapped);
                    InstRec { a: es, b: el, ..rec }
                }
            };
            let nv = slow.append_inst(nb, nrec, func.ty(v), func.fact(v));
            vmap.insert(v, nv);
        }
    }

    for &old_b in &rest_order {
        let nb = bmap[&old_b];
        let remap_t = |t: JumpTarget, slow: &mut Function| -> JumpTarget {
            let mapped_args: Vec<ValueId> = func
                .edge_arg_slice(t.args)
                .iter()
                .map(|&a| mv(a, &vmap))
                .collect();
            let args = if mapped_args.is_empty() {
                RangeU32::EMPTY
            } else {
                slow.push_edge_args(&mapped_args)
            };
            JumpTarget {
                block: bmap[&t.block],
                args,
            }
        };
        let nterm = match func.blocks[old_b.index()].term.clone() {
            Terminator::Goto(t) => Terminator::Goto(remap_t(t, &mut slow)),
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => Terminator::Branch {
                cond: mv(cond, &vmap),
                then_target: remap_t(then_target, &mut slow),
                else_target: remap_t(else_target, &mut slow),
            },
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                let ncases = cases
                    .into_iter()
                    .map(|(k, t)| (k, remap_t(t, &mut slow)))
                    .collect();
                Terminator::Switch {
                    discriminant: mv(discriminant, &vmap),
                    cases: ncases,
                    otherwise: remap_t(otherwise, &mut slow),
                }
            }
            Terminator::Return(v) => Terminator::Return(v.map(|x| mv(x, &vmap))),
            Terminator::Trap { reason } => Terminator::Trap { reason },
            Terminator::Unreachable => Terminator::Unreachable,
        };
        slow.blocks[nb.index()].term = nterm;
    }

    slow.analyze_cfg_and_escapes();
    slow.recompute_uses();
    if kfrc_cfg_ir::verify::verify_function(&slow).is_err() {
        return None;
    }

    // 7. Rewrite `func` in place: clear all slow-only stack slots (zero frame on fast path!),
    //    replace each `target` with a sibling tail-call stub to `slow_sym`, and clear all other
    //    non-shared `rest` blocks!
    let backup_fast = func.clone();
    func.slots.clear();
    let func_u8_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W8,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );
    let cid = func.add_callee(CalleeDecl {
        symbol: slow_sym,
        calling_conv: CallingConv::SysV,
        abi: slow_abi,
        atomic_kind: None,
    });
    let ret_ty = func.return_ty;

    for (tidx, &target) in targets.iter().enumerate() {
        for &old_v in &func.blocks[target.index()].insts {
            func.inst_table.get_mut(old_v).mark_dead();
        }
        func.blocks[target.index()].insts.clear();
        let mut call_args: Vec<u32> = Vec::with_capacity(live_in.len() + target_params.len() + 1);
        if needs_selector {
            let k_cid = func.add_const(ConstData::Scalar(tidx as u128));
            let k_val = func.append_inst(
                target,
                InstRec::new(Opcode::Const, AliasDomain::NONE, k_cid.0, 0, 0),
                func_u8_ty,
                ValueFact::Const(tidx as u64),
            );
            call_args.push(k_val.0);
        }
        for &lv in &live_in {
            call_args.push(lv.0);
        }
        if !needs_selector {
            for &tp in &target_params {
                call_args.push(tp.0);
            }
        }
        let (es, el) = if call_args.is_empty() {
            (0, 0)
        } else {
            func.push_extra(&call_args)
        };
        let call_v = func.append_inst(
            target,
            InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el),
            ret_ty,
            ValueFact::Unknown,
        );
        func.blocks[target.index()].term = if !rest_returns_any {
            Terminator::Trap {
                reason: kfrc_cfg_ir::ir::TrapKind::AssertFailed,
            }
        } else if rest_returns_some {
            Terminator::Return(Some(call_v))
        } else {
            Terminator::Return(None)
        };
    }

    // Clear all non-target, non-shared `rest` blocks (they are now unreachable in `func`).
    for &old_b in &rest_order {
        if targets.contains(&old_b) || kept[old_b.index()] {
            continue;
        }
        for &old_v in &func.blocks[old_b.index()].insts {
            func.inst_table.get_mut(old_v).mark_dead();
        }
        func.blocks[old_b.index()].insts.clear();
        func.blocks[old_b.index()].params.clear();
        func.blocks[old_b.index()].term = Terminator::Unreachable;
    }

    func.analyze_cfg_and_escapes();
    func.recompute_uses();
    if kfrc_cfg_ir::verify::verify_function(func).is_err() {
        *func = backup_fast;
        return None;
    }

    Some(slow)
}

/// Split eligible L-IR functions in `funcs`, returning `(generated_slow_fns, stats)`.
pub fn run_module_fastpath(
    funcs: &mut FxHashMap<String, Function>,
    live_order: &[String],
) -> (Vec<Function>, FastpathStats) {
    let mut stats = FastpathStats::default();
    let mut slow_fns = Vec::new();
    for sym in live_order {
        if sym.ends_with(".slow") {
            continue;
        }
        if let Some(f) = funcs.get_mut(sym)
            && let Some(slow) = try_split_fastpath(f)
        {
            slow_fns.push(slow);
            stats.functions_split += 1;
        }
    }
    (slow_fns, stats)
}

/// L49-safe `LirFunction` fastpath splitter: inspects each sealed `LirFunction`, unseals
/// via `into_unsealed()` ONLY when actually splitting, and unconditionally re-seals BOTH
/// the modified fast path and the synthesized `.slow` helper via `LirFunction::try_seal`.
pub fn run_module_fastpath_lir(
    funcs: &mut FxHashMap<String, kfrc_cfg_ir::LirFunction>,
    live_order: &[String],
) -> Result<(Vec<kfrc_cfg_ir::LirFunction>, FastpathStats), kfrc_cfg_ir::verify::VerifyError> {
    let mut stats = FastpathStats::default();
    let mut slow_fns = Vec::new();
    for sym in live_order {
        if sym.ends_with(".slow") {
            continue;
        }
        let eligible = funcs.get(sym).is_some_and(|f| {
            matches!(f.calling_conv, CallingConv::SysV)
                && !f.abi.c_variadic
                && f.blocks.len() >= 3
        });
        if !eligible {
            continue;
        }
        if let Some(sealed) = funcs.remove(sym) {
            let mut unsealed = sealed.into_unsealed();
            let split_slow = try_split_fastpath(&mut unsealed);
            let resealed = kfrc_cfg_ir::LirFunction::try_seal(unsealed)?;
            funcs.insert(sym.clone(), resealed);
            if let Some(slow) = split_slow {
                slow_fns.push(kfrc_cfg_ir::LirFunction::try_seal(slow)?);
                stats.functions_split += 1;
            }
        }
    }
    Ok((slow_fns, stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{IntegerWidth, Mutability, RecordedTypes, SizeAlign};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};
    use kfrc_cfg_ir::ir::{StackSlotDecl, encode_binop};
    use kfrc_cfg_ir::verify::verify_function;

    fn test_abi(n_args: usize, has_ret: bool) -> FunctionAbi {
        FunctionAbi {
            args: vec![PassMode::Direct; n_args],
            ret: if has_ret { PassMode::Direct } else { PassMode::Ignore },
            c_variadic: false,
        }
    }

    fn emit_const(f: &mut Function, bb: BlockId, val: u64, ty: kfrc_body::TyId) -> ValueId {
        let cid = f.add_const(ConstData::Scalar(u128::from(val)));
        f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            ty,
            ValueFact::Const(val),
        )
    }

    fn add_param(f: &mut Function, ty: kfrc_body::TyId) -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            ty,
            ValueFact::Unknown,
        );
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    }

    #[test]
    fn ipcp_propagates_uniform_const_arg_into_internal_callee() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let mut callee = Function::new("helper_internal", test_abi(2, true), u64_ty, types.clone());
        let p0 = add_param(&mut callee, u64_ty);
        let p1 = add_param(&mut callee, u64_ty);
        let cbb = callee.new_block();
        let sum = callee.append_inst(
            cbb,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), p0.0, p1.0),
            u64_ty,
            ValueFact::Unknown,
        );
        callee.blocks[cbb.index()].term = Terminator::Return(Some(sum));
        callee.recompute_uses();

        let mut caller = Function::new("entry_caller", test_abi(1, true), u64_ty, types);
        let x = add_param(&mut caller, u64_ty);
        let bb0 = caller.new_block();
        let c42 = emit_const(&mut caller, bb0, 42, u64_ty);
        let cid = caller.add_callee(CalleeDecl {
            symbol: "helper_internal".into(),
            calling_conv: CallingConv::SysV,
            abi: test_abi(2, true),
            atomic_kind: None,
        });
        let (es, el) = caller.push_extra(&[x.0, c42.0]);
        let r = caller.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el), u64_ty, ValueFact::Unknown);
        caller.blocks[bb0.index()].term = Terminator::Return(Some(r));
        caller.recompute_uses();

        let mut funcs = FxHashMap::default();
        funcs.insert("helper_internal".into(), callee);
        funcs.insert("entry_caller".into(), caller);
        let mut internals = FxHashSet::default();
        internals.insert("helper_internal".into());
        let taken = FxHashSet::default();

        let st = run_module_ipcp(&mut funcs, &internals, &taken);
        assert_eq!(st.const_args_propagated, 1);
        verify_function(&funcs["helper_internal"]).unwrap();

        let helper_ref = &funcs["helper_internal"];
        let mut callees_map = FxHashMap::default();
        callees_map.insert("helper_internal".into(), helper_ref);
        let res = eval_function(&funcs["entry_caller"], &[EvalValue::Scalar(10)], &callees_map).unwrap();
        assert_eq!(res.value, EvalValue::Scalar(52));
    }

    #[test]
    fn argfacts_upgrades_deref_and_unique_domain_from_private_slot() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ptr_ty = types.intern(
            TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u64_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let mut callee = Function::new("read_slot", test_abi(1, true), u64_ty, types.clone());
        let p = add_param(&mut callee, ptr_ty);
        let cbb = callee.new_block();
        let ld = callee.append_inst(cbb, InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p.0, 0), u64_ty, ValueFact::Unknown);
        callee.blocks[cbb.index()].term = Terminator::Return(Some(ld));
        callee.recompute_uses();

        let mut caller = Function::new("pass_slot", test_abi(0, true), u64_ty, types);
        let bb0 = caller.new_block();
        let slot = caller.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 16,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let sp = caller.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let cid = caller.add_callee(CalleeDecl {
            symbol: "read_slot".into(),
            calling_conv: CallingConv::SysV,
            abi: test_abi(1, true),
            atomic_kind: None,
        });
        let (es, el) = caller.push_extra(&[sp.0]);
        let r = caller.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el), u64_ty, ValueFact::Unknown);
        caller.blocks[bb0.index()].term = Terminator::Return(Some(r));
        caller.recompute_uses();

        let mut funcs = FxHashMap::default();
        funcs.insert("read_slot".into(), callee);
        funcs.insert("pass_slot".into(), caller);
        let mut internals = FxHashSet::default();
        internals.insert("read_slot".into());
        let taken = FxHashSet::default();

        let st = run_module_argfacts(&mut funcs, &internals, &taken);
        assert_eq!(st.deref_args_upgraded, 1);
        assert_eq!(st.noalias_domains_promoted, 1);
        assert_eq!(funcs["read_slot"].deref_args[0], 16);
        assert!(funcs["read_slot"].inst(ld).alias.unique_index().is_some());
        verify_function(&funcs["read_slot"]).unwrap();
    }

    #[test]
    fn fastpath_splits_leaf_fast_return_from_calling_slow_path_and_matches_eval() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));

        // Helper callee `@slow_work(x) = x + 100`
        let mut work = Function::new("slow_work", test_abi(1, true), u64_ty, types.clone());
        let wx = add_param(&mut work, u64_ty);
        let wbb = work.new_block();
        let c100 = emit_const(&mut work, wbb, 100, u64_ty);
        let wres = work.append_inst(wbb, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), wx.0, c100.0), u64_ty, ValueFact::Unknown);
        work.blocks[wbb.index()].term = Terminator::Return(Some(wres));

        // `f(x)`: if `x < 10` return `x + 1` (fast leaf path!) else `return slow_work(x) + 5` (slow path!)
        let mut f = Function::new("lookup", test_abi(1, true), u64_ty, types);
        let x = add_param(&mut f, u64_ty);
        let bb0 = f.new_block();
        let bb_fast = f.new_block();
        let bb_slow = f.new_block();

        let c10 = emit_const(&mut f, bb0, 10, u64_ty);
        let cond = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), x.0, c10.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget { block: bb_fast, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_slow, args: RangeU32::EMPTY },
        };

        let c1 = emit_const(&mut f, bb_fast, 1, u64_ty);
        let fast_r = f.append_inst(bb_fast, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), x.0, c1.0), u64_ty, ValueFact::Unknown);
        f.blocks[bb_fast.index()].term = Terminator::Return(Some(fast_r));

        let cid = f.add_callee(CalleeDecl {
            symbol: "slow_work".into(),
            calling_conv: CallingConv::SysV,
            abi: test_abi(1, true),
            atomic_kind: None,
        });
        let (es, el) = f.push_extra(&[x.0]);
        let called = f.append_inst(bb_slow, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el), u64_ty, ValueFact::Unknown);
        let c5 = emit_const(&mut f, bb_slow, 5, u64_ty);
        let slow_r = f.append_inst(bb_slow, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), called.0, c5.0), u64_ty, ValueFact::Unknown);
        f.blocks[bb_slow.index()].term = Terminator::Return(Some(slow_r));

        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        let slow = try_split_fastpath(&mut f).expect("must split fastpath");
        assert_eq!(slow.symbol, "lookup.slow");
        verify_function(&f).unwrap();
        verify_function(&slow).unwrap();

        let mut callees_orig = FxHashMap::default();
        callees_orig.insert("slow_work".into(), &work);
        let mut callees_split = FxHashMap::default();
        callees_split.insert("slow_work".into(), &work);
        callees_split.insert("lookup.slow".into(), &slow);

        for x_val in [0u64, 5, 9, 10, 42] {
            let r1 = eval_function(&orig, &[EvalValue::Scalar(x_val)], &callees_orig).unwrap();
            let r2 = eval_function(&f, &[EvalValue::Scalar(x_val)], &callees_split).unwrap();
            assert_eq!(r1.value, r2.value, "fastpath mismatch for x={x_val}");
        }
    }

    #[test]
    fn fastpath_moves_slow_only_slot_and_splits_two_slow_targets() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let ptr_ty = types.intern(
            TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u64_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let mut helper = Function::new("slow_h", test_abi(1, true), u64_ty, types.clone());
        let hx = add_param(&mut helper, u64_ty);
        let hbb = helper.new_block();
        let c7 = emit_const(&mut helper, hbb, 7, u64_ty);
        let hres = helper.append_inst(hbb, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), hx.0, c7.0), u64_ty, ValueFact::Unknown);
        helper.blocks[hbb.index()].term = Terminator::Return(Some(hres));

        // `multi(x)`: x == 0 -> return 1 (fast leaf!), x == 1 -> use stack slot + call slow_h(x),
        // else -> call slow_h(x) + 100!
        let mut f = Function::new("multi", test_abi(1, true), u64_ty, types);
        let x = add_param(&mut f, u64_ty);
        let slot = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let bb_fast = f.new_block();
        let bb_check1 = f.new_block();
        let bb_s1 = f.new_block();
        let bb_s2 = f.new_block();

        let c0 = emit_const(&mut f, bb0, 0, u64_ty);
        let is0 = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), x.0, c0.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond: is0,
            then_target: JumpTarget { block: bb_fast, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_check1, args: RangeU32::EMPTY },
        };

        let c1f = emit_const(&mut f, bb_fast, 1, u64_ty);
        f.blocks[bb_fast.index()].term = Terminator::Return(Some(c1f));

        let c1 = emit_const(&mut f, bb_check1, 1, u64_ty);
        let is1 = f.append_inst(bb_check1, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), x.0, c1.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb_check1.index()].term = Terminator::Branch {
            cond: is1,
            then_target: JumpTarget { block: bb_s1, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_s2, args: RangeU32::EMPTY },
        };

        // `bb_s1`: uses slow-only stack slot + calls `slow_h(x)`
        let sp = f.append_inst(bb_s1, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let cid = f.add_callee(CalleeDecl {
            symbol: "slow_h".into(),
            calling_conv: CallingConv::SysV,
            abi: test_abi(1, true),
            atomic_kind: None,
        });
        let (es1, el1) = f.push_extra(&[x.0]);
        let r1 = f.append_inst(bb_s1, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es1, el1), u64_ty, ValueFact::Unknown);
        f.append_inst(bb_s1, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, sp.0, r1.0), u64_ty, ValueFact::Unknown);
        let ld1 = f.append_inst(bb_s1, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, sp.0, 0), u64_ty, ValueFact::Unknown);
        f.blocks[bb_s1.index()].term = Terminator::Return(Some(ld1));

        // `bb_s2`: calls `slow_h(x) + 100`
        let (es2, el2) = f.push_extra(&[x.0]);
        let r2 = f.append_inst(bb_s2, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es2, el2), u64_ty, ValueFact::Unknown);
        let c100 = emit_const(&mut f, bb_s2, 100, u64_ty);
        let r2p = f.append_inst(bb_s2, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), r2.0, c100.0), u64_ty, ValueFact::Unknown);
        f.blocks[bb_s2.index()].term = Terminator::Return(Some(r2p));

        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        let slow = try_split_fastpath(&mut f).expect("must split slow-only slot + 2 targets");
        assert!(f.slots.is_empty(), "fastpath must have 0 stack slots!");
        assert_eq!(slow.slots.len(), 1, "slow helper must own the stack slot!");
        verify_function(&f).unwrap();
        verify_function(&slow).unwrap();

        let mut c_orig = FxHashMap::default();
        c_orig.insert("slow_h".into(), &helper);
        let mut c_split = FxHashMap::default();
        c_split.insert("slow_h".into(), &helper);
        c_split.insert("multi.slow".into(), &slow);
        for x_val in [0u64, 1, 2, 50] {
            let e1 = eval_function(&orig, &[EvalValue::Scalar(x_val)], &c_orig).unwrap();
            let e2 = eval_function(&f, &[EvalValue::Scalar(x_val)], &c_split).unwrap();
            assert_eq!(e1.value, e2.value, "multi-target fastpath mismatch for x={x_val}");
        }
    }
}
