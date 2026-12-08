//! Intra-function devirtualization through CFG joins and `.rodata` vtables (`devirt`).
//!
//! Adapted for `kfrc-cfg-ir` from `0xtlt/forge` (`forge-opt/src/devirt.rs`, MIT OR Apache-2.0):
//!
//! Traces pointer values back to bounded sets (`<= 4`) of `(symbol, byte_offset)` targets
//! through:
//! - `Opcode::SymbolAddr` and `ConstData::SymbolAddress`
//! - `Opcode::Copy`, `Cast(PtrToPtr | Transmute)`
//! - Constant offsets (`FieldAddr`, `IndexAddr(_, Const)`, `BinOp(Add/Sub/Offset, Const)`)
//! - `Opcode::BlockParam` (merging all incoming edges, cycle-safe)
//! - `Opcode::Select` (merging `then` and `else` arms)
//! - `Opcode::Load` from immutable `.rodata` objects (`Function::data_objects` plus optional
//!   module-wide `.rodata` map), folding when every target table holds the exact same
//!   relocation or scalar constant at that offset.
//!
//! When a `CallIndirect` callee pointer resolves to a single `(sym, 0)`, rewrites it directly
//! into `Opcode::Call`! Also folds any `Load` whose vtable set agrees on a single relocation or
//! constant, and replaces uniform-symbol `BlockParam`s with direct `SymbolAddr`s.

use std::collections::HashMap;

use kfrc_body::fx_hash::HashMap as FxHashMap;
use kfrc_body::{BinaryOp, CastKind, DataObject, TypeOracle};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, Terminator,
    ValueFact, ValueId, decode_binop, decode_cast,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DevirtStats {
    pub calls_devirtualized: u32,
    pub vtable_loads_folded: u32,
    pub uniform_params_replaced: u32,
}

const MAX_TARGETS: usize = 4;
const MAX_VISITS: u32 = 512;
const CLOSED: usize = usize::MAX;

#[derive(Clone, PartialEq, Eq, Debug)]
enum RodataSlot {
    Addr(String, i64),
    Bits(u64),
}

type Target = (String, i64);

fn scalar_const_i64(func: &Function, v: ValueId) -> Option<i64> {
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c as i64);
    }
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let Some(ConstData::Scalar(c)) = func.consts.get(rec.aux as usize)
    {
        return Some(*c as i64);
    }
    None
}

fn find_rodata<'a>(
    func: &'a Function,
    module_data: Option<&'a FxHashMap<String, DataObject>>,
    sym: &str,
) -> Option<&'a DataObject> {
    if let Some(obj) = func
        .data_objects
        .iter()
        .find(|o| o.symbol == sym && !o.writable && !o.thread_local)
    {
        return Some(obj);
    }
    if let Some(map) = module_data
        && let Some(obj) = map.get(sym)
        && !obj.writable
        && !obj.thread_local
    {
        return Some(obj);
    }
    None
}

fn read_rodata_slot(
    func: &Function,
    module_data: Option<&FxHashMap<String, DataObject>>,
    sym: &str,
    off: i64,
    size: u64,
) -> Option<RodataSlot> {
    let obj = find_rodata(func, module_data, sym)?;
    if off < 0 || size == 0 || size > 8 {
        return None;
    }
    let start = off as usize;
    let end = start.checked_add(size as usize)?;
    if end > obj.bytes.len() {
        return None;
    }
    let mut matched_reloc: Option<RodataSlot> = None;
    for r in &obj.relocations {
        let rs = r.offset as usize;
        let re = rs.saturating_add(8);
        if rs < end && start < re {
            if matched_reloc.is_some() || rs != start || size != 8 {
                return None;
            }
            matched_reloc = Some(RodataSlot::Addr(r.target.clone(), r.addend));
        }
    }
    if let Some(slot) = matched_reloc {
        return Some(slot);
    }
    let mut buf = [0u8; 8];
    buf[..size as usize].copy_from_slice(&obj.bytes[start..end]);
    Some(RodataSlot::Bits(u64::from_le_bytes(buf)))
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

fn add_target(set: &mut Vec<Target>, t: Target) -> bool {
    if !set.contains(&t) {
        if set.len() >= MAX_TARGETS {
            return false;
        }
        set.push(t);
    }
    true
}

struct Walk<'a> {
    func: &'a Function,
    module_data: Option<&'a FxHashMap<String, DataObject>>,
    /// BlockId -> list of incoming `JumpTarget`s targeting this block.
    incoming: Vec<Vec<JumpTarget>>,
    /// ValueId -> owning `(BlockId, param_index)` for `Opcode::BlockParam`.
    bp_owner: HashMap<ValueId, (BlockId, usize)>,
    memo: HashMap<ValueId, Option<Vec<Target>>>,
    open: Vec<ValueId>,
    visits: u32,
}

impl<'a> Walk<'a> {
    fn new(func: &'a Function, module_data: Option<&'a FxHashMap<String, DataObject>>) -> Self {
        let mut incoming = vec![Vec::new(); func.blocks.len()];
        let mut bp_owner = HashMap::new();
        for (bi, blk) in func.blocks.iter().enumerate() {
            let bb = BlockId(bi as u32);
            for (k, &p) in blk.params.iter().enumerate() {
                bp_owner.insert(p, (bb, k));
            }
            for t in term_targets(&blk.term) {
                if t.block.index() < incoming.len() {
                    incoming[t.block.index()].push(t);
                }
            }
        }
        Self {
            func,
            module_data,
            incoming,
            bp_owner,
            memo: HashMap::new(),
            open: Vec::new(),
            visits: 0,
        }
    }

    fn targets(&mut self, v: ValueId) -> Option<(Vec<Target>, usize)> {
        if let Some(known) = self.memo.get(&v) {
            return known.clone().map(|s| (s, CLOSED));
        }
        if let Some(at) = self.open.iter().position(|&p| p == v) {
            return Some((Vec::new(), at));
        }
        self.visits += 1;
        if self.visits > MAX_VISITS {
            return None;
        }
        let found = self.follow(v);
        match &found {
            Some((set, CLOSED)) => {
                self.memo.insert(v, Some(set.clone()));
            }
            Some(_) => {}
            None => {
                self.memo.insert(v, None);
            }
        }
        found
    }

    fn follow(&mut self, v: ValueId) -> Option<(Vec<Target>, usize)> {
        let rec = self.func.inst(v);
        if rec.is_dead() {
            return None;
        }
        match rec.op {
            Opcode::SymbolAddr => {
                let sym = self.func.symbols.get(rec.aux as usize)?.clone();
                Some((vec![(sym, 0)], CLOSED))
            }
            Opcode::Const => {
                if let Some(ConstData::SymbolAddress { symbol, addend }) =
                    self.func.consts.get(rec.aux as usize)
                {
                    let sym = self.func.symbols.get(symbol.index())?.clone();
                    Some((vec![(sym, *addend)], CLOSED))
                } else {
                    None
                }
            }
            Opcode::Copy => self.targets(ValueId(rec.a)),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                self.targets(ValueId(rec.a))
            }
            // Trace fat-pointer (`&dyn Trait` / `(data, vtable)`) extraction through `PackWords`,
            // `MakeAggregate`, and `MakeSlice`!
            Opcode::ExtractWord | Opcode::Field => {
                let idx = rec.aux as usize;
                let mut src = ValueId(rec.a);
                for _ in 0..4 {
                    let sr = self.func.inst(src);
                    if sr.op == Opcode::Copy
                        || (sr.op == Opcode::Cast
                            && matches!(
                                decode_cast(sr.aux),
                                CastKind::PtrToPtr | CastKind::Transmute
                            ))
                    {
                        src = ValueId(sr.a);
                    } else {
                        break;
                    }
                }
                let sr = self.func.inst(src);
                match sr.op {
                    Opcode::PackWords | Opcode::MakeSlice if idx == 0 => {
                        self.targets(ValueId(sr.a))
                    }
                    Opcode::PackWords | Opcode::MakeSlice if idx == 1 => {
                        self.targets(ValueId(sr.b))
                    }
                    Opcode::MakeAggregate => {
                        let fields = self.func.extra_slice(sr.a, sr.b);
                        let &raw = fields.get(idx)?;
                        self.targets(ValueId(raw))
                    }
                    _ => None,
                }
            }
            Opcode::FieldAddr => {
                let (set, low) = self.targets(ValueId(rec.a))?;
                if low != CLOSED {
                    return None;
                }
                let delta = i64::from(rec.aux);
                let mut out = Vec::with_capacity(set.len());
                for (sym, off) in set {
                    out.push((sym, off.checked_add(delta)?));
                }
                Some((out, CLOSED))
            }
            Opcode::IndexAddr => {
                let k = scalar_const_i64(self.func, ValueId(rec.b))?;
                let delta = k.checked_mul(i64::from(rec.aux))?;
                let (set, low) = self.targets(ValueId(rec.a))?;
                if low != CLOSED {
                    return None;
                }
                let mut out = Vec::with_capacity(set.len());
                for (sym, off) in set {
                    out.push((sym, off.checked_add(delta)?));
                }
                Some((out, CLOSED))
            }
            Opcode::BinOp => {
                let bop = decode_binop(rec.aux);
                let (base, delta) = match bop {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                        if let Some(k) = scalar_const_i64(self.func, ValueId(rec.b)) {
                            (ValueId(rec.a), k)
                        } else if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                            && let Some(k) = scalar_const_i64(self.func, ValueId(rec.a))
                        {
                            (ValueId(rec.b), k)
                        } else {
                            return None;
                        }
                    }
                    BinaryOp::Sub | BinaryOp::SubUnchecked => {
                        let k = scalar_const_i64(self.func, ValueId(rec.b))?;
                        (ValueId(rec.a), k.checked_neg()?)
                    }
                    _ => return None,
                };
                let (set, low) = self.targets(base)?;
                if low != CLOSED {
                    return None;
                }
                let mut out = Vec::with_capacity(set.len());
                for (sym, off) in set {
                    out.push((sym, off.checked_add(delta)?));
                }
                Some((out, CLOSED))
            }
            Opcode::Select => {
                let (s1, l1) = self.targets(ValueId(rec.a))?;
                let (s2, l2) = self.targets(ValueId(rec.b))?;
                let mut out = s1;
                for t in s2 {
                    if !add_target(&mut out, t) {
                        return None;
                    }
                }
                Some((out, l1.min(l2)))
            }
            Opcode::BlockParam => {
                let &(bb, k) = self.bp_owner.get(&v)?;
                let edges = self.incoming[bb.index()].clone();
                if edges.is_empty() {
                    return None;
                }
                let depth = self.open.len();
                self.open.push(v);
                let mut out = Vec::new();
                let mut low = CLOSED;
                let mut ok = true;
                for jt in edges {
                    let arg = self.func.edge_arg_slice(jt.args).get(k).copied();
                    let Some((s, l)) = arg.and_then(|a| self.targets(a)) else {
                        ok = false;
                        break;
                    };
                    low = low.min(l);
                    for t in s {
                        if !add_target(&mut out, t) {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        break;
                    }
                }
                self.open.pop();
                if !ok || out.is_empty() {
                    return None;
                }
                if low == depth {
                    low = CLOSED;
                }
                Some((out, low))
            }
            Opcode::Load => {
                let sz = self.func.types.size_align(self.func.ty(v)).map_or(0, |sa| sa.size);
                if sz != 8 {
                    return None;
                }
                let (bases, low) = self.targets(ValueId(rec.a))?;
                if low != CLOSED || bases.is_empty() {
                    return None;
                }
                let mut out = Vec::new();
                for (sym, off) in bases {
                    let total = off.checked_add(i64::from(rec.aux))?;
                    match read_rodata_slot(self.func, self.module_data, &sym, total, 8)? {
                        RodataSlot::Addr(t_sym, t_add) => {
                            if !add_target(&mut out, (t_sym, t_add)) {
                                return None;
                            }
                        }
                        RodataSlot::Bits(_) => return None,
                    }
                }
                Some((out, CLOSED))
            }
            _ => None,
        }
    }
}

fn replace_all_uses(func: &mut Function, from: ValueId, to: ValueId) {
    for vi in 0..func.insts.len() {
        let rec = func.insts[vi];
        if rec.is_dead() {
            continue;
        }
        match rec.op {
            Opcode::Param
            | Opcode::BlockParam
            | Opcode::Const
            | Opcode::SlotAddr
            | Opcode::SymbolAddr
            | Opcode::TlsAddr
            | Opcode::Escape => {}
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
            | Opcode::Assume
            | Opcode::ExtractWord
            | Opcode::VecUnary => {
                if ValueId(rec.a) == from {
                    func.insts[vi].a = to.0;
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
            | Opcode::HeapFree
            | Opcode::PackWords
            | Opcode::VecBinOp => {
                if ValueId(rec.a) == from {
                    func.insts[vi].a = to.0;
                }
                if ValueId(rec.b) == from {
                    func.insts[vi].b = to.0;
                }
            }
            Opcode::Select => {
                if ValueId(rec.aux) == from {
                    func.insts[vi].aux = to.0;
                }
                if ValueId(rec.a) == from {
                    func.insts[vi].a = to.0;
                }
                if ValueId(rec.b) == from {
                    func.insts[vi].b = to.0;
                }
            }
            Opcode::MakeAggregate
            | Opcode::MakeVariant
            | Opcode::Call
            | Opcode::CallIndirect
            | Opcode::InlineAsm
            | Opcode::CopyBytes
            | Opcode::IntIntrinsic
            | Opcode::FloatIntrinsic
            | Opcode::VecOp3 => {
                let s = rec.a as usize;
                let l = rec.b as usize;
                for raw in &mut func.extra[s..s + l] {
                    if ValueId(*raw) == from {
                        *raw = to.0;
                    }
                }
            }
        }
    }
    for bi in 0..func.blocks.len() {
        let mut term = func.blocks[bi].term.clone();
        let rw = |edge_args: &mut [ValueId], range: kfrc_cfg_ir::ir::RangeU32| {
            let s = range.start as usize;
            let l = range.len as usize;
            for a in &mut edge_args[s..s + l] {
                if *a == from {
                    *a = to;
                }
            }
        };
        match &mut term {
            Terminator::Goto(t) => rw(&mut func.edge_args, t.args),
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                if *cond == from {
                    *cond = to;
                }
                rw(&mut func.edge_args, then_target.args);
                rw(&mut func.edge_args, else_target.args);
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                if *discriminant == from {
                    *discriminant = to;
                }
                for (_, t) in cases.iter_mut() {
                    rw(&mut func.edge_args, t.args);
                }
                rw(&mut func.edge_args, otherwise.args);
            }
            Terminator::Return(Some(v)) => {
                if *v == from {
                    *v = to;
                }
            }
            Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => {}
        }
        func.blocks[bi].term = term;
    }
}

/// Run intra-function devirtualization + uniform vtable load folding.
/// Pass `module_data = Some(&all_data)` when module-wide `.rodata` objects are available.
pub fn run_devirt(
    func: &mut Function,
    module_data: Option<&FxHashMap<String, DataObject>>,
) -> DevirtStats {
    let mut stats = DevirtStats::default();
    let has_rodata = !func.data_objects.is_empty()
        || module_data.is_some_and(|m| !m.is_empty());
    let has_indirect = func
        .blocks
        .iter()
        .any(|b| b.insts.iter().any(|&v| !func.inst(v).is_dead() && func.inst(v).op == Opcode::CallIndirect));
    if !has_indirect && !has_rodata {
        return stats;
    }

    let mut devirt_calls: Vec<(ValueId, String)> = Vec::new();
    let mut fold_loads: Vec<(BlockId, ValueId, RodataSlot)> = Vec::new();
    let mut uniform_bps: Vec<(BlockId, ValueId, String, i64)> = Vec::new();

    {
        let mut walk = Walk::new(func, module_data);

        // 1. Check `CallIndirect` targets.
        for blk in &func.blocks {
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                if rec.op == Opcode::CallIndirect && rec.b >= 1 {
                    let callee_ptr = ValueId(func.extra_slice(rec.a, rec.b)[0]);
                    if let Some((targets, CLOSED)) = walk.targets(callee_ptr)
                        && targets.len() == 1
                        && targets[0].1 == 0
                    {
                        devirt_calls.push((v, targets[0].0.clone()));
                    }
                }
            }
        }

        // 2. Check `Load` from bounded vtable sets where all tables agree at that offset.
        if has_rodata {
            for (bi, blk) in func.blocks.iter().enumerate() {
                let bb = BlockId(bi as u32);
                for &v in &blk.insts {
                    let rec = func.inst(v);
                    if rec.is_dead() || rec.op != Opcode::Load {
                        continue;
                    }
                    let sz = func.types.size_align(func.ty(v)).map_or(0, |sa| sa.size);
                    if sz == 0 || sz > 8 {
                        continue;
                    }
                    let Some((bases, CLOSED)) = walk.targets(ValueId(rec.a)) else {
                        continue;
                    };
                    if bases.is_empty() {
                        continue;
                    }
                    let mut agreed: Option<RodataSlot> = None;
                    let mut all_same = true;
                    for (sym, off) in bases {
                        let Some(total) = off.checked_add(i64::from(rec.aux)) else {
                            all_same = false;
                            break;
                        };
                        let Some(slot) = read_rodata_slot(func, module_data, &sym, total, sz) else {
                            all_same = false;
                            break;
                        };
                        if let Some(prev) = &agreed {
                            if *prev != slot {
                                all_same = false;
                                break;
                            }
                        } else {
                            agreed = Some(slot);
                        }
                    }
                    if all_same
                        && let Some(slot) = agreed
                    {
                        fold_loads.push((bb, v, slot));
                    }
                }
            }
        }

        // 3. Check `BlockParam`s that hold the exact same symbol address on every incoming edge.
        for (bi, blk) in func.blocks.iter().enumerate() {
            let bb = BlockId(bi as u32);
            for &p in &blk.params {
                if let Some((targets, CLOSED)) = walk.targets(p)
                    && targets.len() == 1
                {
                    uniform_bps.push((bb, p, targets[0].0.clone(), targets[0].1));
                }
            }
        }
    }

    // Apply `CallIndirect` -> `Call` rewrites!
    for (v, sym) in devirt_calls {
        let rec = func.inst(v);
        if rec.is_dead() || rec.op != Opcode::CallIndirect || rec.b < 1 {
            continue;
        }
        let abi = func.indirect_abis[rec.aux as usize].clone();
        let args: Vec<u32> = func.extra_slice(rec.a, rec.b)[1..].to_vec();
        let cid = func.add_callee(CalleeDecl {
            symbol: sym,
            calling_conv: CallingConv::SysV,
            abi,
            atomic_kind: None,
        });
        let (es, el) = if args.is_empty() {
            (0, 0)
        } else {
            func.push_extra(&args)
        };
        func.insts[v.index()] = InstRec::new(Opcode::Call, rec.alias, cid.0, es, el);
        stats.calls_devirtualized += 1;
    }

    // Apply agreed `.rodata` `Load` folds!
    for (bb, v, slot) in fold_loads {
        let ty = func.ty(v);
        let replacement = match slot {
            RodataSlot::Addr(sym, addend) => {
                let sid = func.intern_symbol(&sym);
                if addend == 0 {
                    func.alloc_inst(
                        InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sid.0, 0, 0),
                        ty,
                        ValueFact::NonNull,
                    )
                } else {
                    let cid = func.add_const(ConstData::SymbolAddress {
                        symbol: sid,
                        addend,
                    });
                    func.alloc_inst(
                        InstRec::new(Opcode::Const, AliasDomain::READONLY_CONST, cid.0, 0, 0),
                        ty,
                        ValueFact::NonNull,
                    )
                }
            }
            RodataSlot::Bits(bits) => {
                let cid = func.add_const(ConstData::Scalar(u128::from(bits)));
                func.alloc_inst(
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                    ty,
                    ValueFact::Const(bits),
                )
            }
        };
        if let Some(pos) = func.blocks[bb.index()].insts.iter().position(|&x| x == v) {
            func.blocks[bb.index()].insts[pos] = replacement;
            func.insts[v.index()].mark_dead();
            replace_all_uses(func, v, replacement);
            stats.vtable_loads_folded += 1;
        }
    }

    // Apply uniform-symbol `BlockParam` replacements (inserted at top of `bb`).
    for (bb, bp, sym, addend) in uniform_bps {
        let ty = func.ty(bp);
        let sid = func.intern_symbol(&sym);
        let sym_val = if addend == 0 {
            func.alloc_inst(
                InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sid.0, 0, 0),
                ty,
                ValueFact::NonNull,
            )
        } else {
            let cid = func.add_const(ConstData::SymbolAddress {
                symbol: sid,
                addend,
            });
            func.alloc_inst(
                InstRec::new(Opcode::Const, AliasDomain::READONLY_CONST, cid.0, 0, 0),
                ty,
                ValueFact::NonNull,
            )
        };
        func.blocks[bb.index()].insts.insert(0, sym_val);
        replace_all_uses(func, bp, sym_val);
        stats.uniform_params_replaced += 1;
    }

    if stats.calls_devirtualized > 0
        || stats.vtable_loads_folded > 0
        || stats.uniform_params_replaced > 0
    {
        func.recompute_uses();
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{
        DataBinding, DataRelocation, FunctionAbi, IntegerWidth, Mutability, PassMode,
        RecordedTypes, SizeAlign, TypeShape,
    };
    use kfrc_cfg_ir::ir::RangeU32;
    use kfrc_cfg_ir::verify::verify_function;

    fn test_abi(n_args: usize, has_ret: bool) -> FunctionAbi {
        FunctionAbi {
            args: vec![PassMode::Direct; n_args],
            ret: if has_ret { PassMode::Direct } else { PassMode::Ignore },
            c_variadic: false,
        }
    }

    #[test]
    fn devirt_resolves_vtable_through_join_and_converts_call_indirect() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let ptr_ty = types.intern(
            TypeShape::RawPointer { mutability: Mutability::Not, pointee: u64_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let mut f = Function::new("dyn_dispatch", test_abi(2, true), u64_ty, types);
        let cond_p = {
            let v = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), bool_ty, ValueFact::Unknown);
            f.param_values.push(v);
            f.param_tys.push(bool_ty);
            v
        };
        let self_p = {
            let v = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty, ValueFact::Unknown);
            f.param_values.push(v);
            f.param_tys.push(u64_ty);
            v
        };

        // Two distinct vtables whose slot +24 both point to the SAME concrete method `@impl_method`!
        let make_vt = |name: &str| DataObject {
            symbol: name.into(),
            bytes: vec![0u8; 32],
            align: 8,
            writable: false,
            thread_local: false,
            unnamed_address: true,
            binding: DataBinding::Local,
            relocations: vec![DataRelocation {
                offset: 24,
                target: "impl_method".into(),
                addend: 0,
            }],
        };
        f.data_objects.push(make_vt(".Lvtable_a"));
        f.data_objects.push(make_vt(".Lvtable_b"));

        let bb0 = f.new_block();
        let bb_a = f.new_block();
        let bb_b = f.new_block();
        let bb_j = f.new_block();

        f.blocks[bb0.index()].term = Terminator::Branch {
            cond: cond_p,
            then_target: JumpTarget { block: bb_a, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_b, args: RangeU32::EMPTY },
        };

        let sa = f.intern_symbol(".Lvtable_a");
        let va = f.append_inst(bb_a, InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sa.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let ea = f.push_edge_args(&[va]);
        f.blocks[bb_a.index()].term = Terminator::Goto(JumpTarget { block: bb_j, args: ea });

        let sb = f.intern_symbol(".Lvtable_b");
        let vb = f.append_inst(bb_b, InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sb.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let eb = f.push_edge_args(&[vb]);
        f.blocks[bb_b.index()].term = Terminator::Goto(JumpTarget { block: bb_j, args: eb });

        let vt_p = f.add_block_param(bb_j, ptr_ty);
        let method_fn = f.append_inst(bb_j, InstRec::new(Opcode::Load, AliasDomain::READONLY_CONST, 24, vt_p.0, 0), ptr_ty, ValueFact::NonNull);
        let abi_idx = f.indirect_abis.len() as u32;
        f.indirect_abis.push(test_abi(1, true));
        let (es, el) = f.push_extra(&[method_fn.0, self_p.0]);
        let res = f.append_inst(bb_j, InstRec::new(Opcode::CallIndirect, AliasDomain::SHARED_UNKNOWN, abi_idx, es, el), u64_ty, ValueFact::Unknown);
        f.blocks[bb_j.index()].term = Terminator::Return(Some(res));

        f.recompute_uses();
        verify_function(&f).unwrap();

        let st = run_devirt(&mut f, None);
        verify_function(&f).unwrap();
        assert_eq!(st.calls_devirtualized, 1);
        assert_eq!(st.vtable_loads_folded, 1);
        assert!(f.callees.iter().any(|c| c.symbol == "impl_method"));
        assert!(f.insts.iter().all(|r| r.is_dead() || r.op != Opcode::CallIndirect));
    }
}
