//! Tracked query oracle (F14 closure), semantic summaries, FuncTier classification,
//! Layout-Shape polymorphism (`ShapeKey`), and function-level content-addressed `CodeCache`.
//!
//! Absorbs Issue #24 P0.4, P0.5 (`FuncTier`), P1.2 (Shape Polymorphism), and P1.5 (CodeCache & Safe ICF).

use std::cell::RefCell;
use std::hash::{Hash, Hasher};

use kfrc_body::fx_hash::{FxHasher, HashMap};
use kfrc_body::{EncodedFunction, PassMode, RecordedTypes, SizeAlign, TyId, TypeOracle, TypeShape};

use crate::ir::{CallingConv, Function, Opcode, Terminator, ValueFact};

/// Hot/cold compilation tier (inspired by TPDE & `forge` `FuncFlags`, Issue #24 P0.5).
///
/// 80%–90% of Rust functions have no loops and small bodies; they take the ultra-fast
/// `FastScalar` codegen lane (single-pass linear scan + minimal passes), reserving
/// heavy loop optimizations and SSA tree-scan/chordal coloring for `HotLoop`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FuncTier {
    /// Loop-free or cold function: skips Phase 2 loop passes and uses fast linear-scan RegAlloc.
    FastScalar,
    /// Contains loops or marked hot: enables Phase 2 (BCE, LICM, Perceus, Vectorization)
    /// and SSA tree-scan/chordal register allocation with constant rematerialization.
    HotLoop,
}

/// Lightweight summary computed in one linear pass over S-IR (used for on-the-fly
/// partial-evaluation inlining, call-effect reasoning, and F14 cache keys).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FunctionSummary {
    pub symbol: String,
    pub tier: FuncTier,
    pub live_insts: u32,
    pub hot_insts: u32,
    pub cold_insts: u32,
    pub block_count: u32,
    pub has_loops: bool,
    pub is_pure: bool,
    pub may_write_memory: bool,
    pub may_trap: bool,
    pub calls_external: bool,
    /// If the function always returns a single known enum variant, records its index.
    pub constant_return_variant: Option<u32>,
    /// If the function simply returns parameter `i` unchanged (identity wrapper).
    pub passthrough_param: Option<u32>,
    /// Bitmask of parameters whose alias domain may escape during the call.
    pub escaping_params: u64,
    /// Deterministic structural hash of this summary for F14 dependency keys.
    pub fingerprint: u64,
}

impl FunctionSummary {
    pub fn compute(func: &Function) -> Self {
        let mut live_insts = 0u32;
        let mut hot_insts = 0u32;
        let mut cold_insts = 0u32;
        let mut may_write_memory = false;
        let mut may_trap = false;
        let mut calls_external = false;
        let mut escaping_params = 0u64;

        for block in &func.blocks {
            if matches!(block.term, Terminator::Trap { .. }) {
                may_trap = true;
            }
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                live_insts += 1;
                if block.is_cold {
                    cold_insts += 1;
                } else {
                    hot_insts += 1;
                }
                match rec.op {
                    Opcode::Store | Opcode::CopyBytes | Opcode::HeapAlloc | Opcode::HeapFree => {
                        may_write_memory = true;
                    }
                    Opcode::BoundsCheck => may_trap = true,
                    Opcode::Call | Opcode::CallIndirect => {
                        may_write_memory = true;
                        may_trap = true;
                        calls_external = true;
                    }
                    Opcode::Escape => {
                        if let Some(u) = rec.alias.unique_index() {
                            escaping_params |= 1u64 << u;
                        }
                    }
                    Opcode::BinOp if rec.is_pinned() => {
                        may_trap = true;
                    }
                    _ => {}
                }
            }
        }

        // Check return properties (single constant variant or identity param passthrough).
        let mut ret_variant: Option<Option<u32>> = None;
        let mut ret_param: Option<Option<u32>> = None;
        for block in &func.blocks {
            if let Terminator::Return(Some(rv)) = block.term {
                let kv = match func.fact(rv) {
                    ValueFact::KnownVariant(v) => Some(v),
                    _ => None,
                };
                ret_variant = match ret_variant {
                    None => Some(kv),
                    Some(prev) if prev == kv => Some(prev),
                    Some(_) => Some(None),
                };
                let rec = func.inst(rv);
                let pp = if rec.op == Opcode::Param {
                    Some(rec.aux)
                } else {
                    None
                };
                ret_param = match ret_param {
                    None => Some(pp),
                    Some(prev) if prev == pp => Some(prev),
                    Some(_) => Some(None),
                };
            }
        }

        let is_pure = !may_write_memory && !may_trap && !calls_external;
        let tier = if func.has_loops {
            FuncTier::HotLoop
        } else {
            FuncTier::FastScalar
        };

        let mut summary = Self {
            symbol: func.symbol.clone(),
            tier,
            live_insts,
            hot_insts,
            cold_insts,
            block_count: func.blocks.len() as u32,
            has_loops: func.has_loops,
            is_pure,
            may_write_memory,
            may_trap,
            calls_external,
            constant_return_variant: ret_variant.flatten(),
            passthrough_param: ret_param.flatten(),
            escaping_params,
            fingerprint: 0,
        };
        let mut h = FxHasher::default();
        summary.hash(&mut h);
        summary.fingerprint = h.finish();
        summary
    }

    /// Disciplined profitability check for on-the-fly partial-evaluation inlining.
    /// Keeps `.text` tight by reserving larger budgets for loops, constant/variant folding,
    /// and zero-duplication sole-call-site callees.
    pub fn should_inline_at(&self, callsite_in_loop: bool, has_const_or_variant_arg: bool) -> bool {
        if self.passthrough_param.is_some() || self.hot_insts <= 6 {
            return true;
        }
        if self.has_loops && !callsite_in_loop {
            return false;
        }
        if callsite_in_loop {
            self.hot_insts <= 28 && self.block_count <= 6
        } else if has_const_or_variant_arg {
            self.hot_insts <= 24 && self.block_count <= 6
        } else {
            self.hot_insts <= 14 && self.block_count <= 4
        }
    }
}

/// Canonical Layout-Shape key for Shape Polymorphism (Issue #24 P1.2: Swift Witness + Go GC-Shape).
///
/// Two distinct monomorphized functions (e.g., `Vec<*const Foo>::len` and `Vec<*const Bar>::len`,
/// or `slice_get::<u64>` and `slice_get::<i64>`) with identical physical ABI layout, slot sizes,
/// and normalized opcode/control structure share the exact same `ShapeKey` and can share one
/// compiled machine-code body via Safe ICF / alias export!
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ShapeKey {
    pub param_modes: Vec<PassMode>,
    pub param_sizes: Vec<Option<SizeAlign>>,
    pub ret_mode: PassMode,
    pub ret_size: Option<SizeAlign>,
    pub calling_conv: CallingConv,
    pub normalized_ir_hash: u64,
}

impl ShapeKey {
    pub fn compute(func: &Function) -> Self {
        let param_sizes = func
            .param_tys
            .iter()
            .map(|&ty| func.types.size_align(ty))
            .collect();
        let ret_size = func.types.size_align(func.return_ty);

        // Hash the normalized IR structure independent of nominal ADT names or symbol name!
        let mut h = FxHasher::default();
        func.blocks.len().hash(&mut h);
        func.slots.len().hash(&mut h);
        for slot in &func.slots {
            slot.size.hash(&mut h);
            slot.align.hash(&mut h);
            slot.alias.0.hash(&mut h);
        }
        for block in &func.blocks {
            block.params.len().hash(&mut h);
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                (rec.op as u8).hash(&mut h);
                rec.flags.hash(&mut h);
                rec.alias.0.hash(&mut h);
                match rec.op {
                    Opcode::Const => {
                        func.consts[rec.aux as usize].hash(&mut h);
                    }
                    Opcode::Call => {
                        let callee = &func.callees[rec.aux as usize];
                        callee.symbol.hash(&mut h);
                        callee.calling_conv.hash(&mut h);
                        rec.b.hash(&mut h);
                    }
                    Opcode::SymbolAddr | Opcode::TlsAddr => {
                        func.symbols[rec.aux as usize].hash(&mut h);
                    }
                    _ => {
                        rec.aux.hash(&mut h);
                        rec.a.hash(&mut h);
                        rec.b.hash(&mut h);
                    }
                }
                if let Some(sa) = func.types.size_align(func.ty(v)) {
                    sa.hash(&mut h);
                }
                if let Some((bits, signed)) = func.scalar_int_info(func.ty(v)) {
                    bits.hash(&mut h);
                    signed.hash(&mut h);
                }
            }
            match &block.term {
                Terminator::Goto(t) => {
                    0u8.hash(&mut h);
                    t.block.0.hash(&mut h);
                    func.edge_arg_slice(t.args).hash(&mut h);
                }
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => {
                    1u8.hash(&mut h);
                    cond.0.hash(&mut h);
                    then_target.block.0.hash(&mut h);
                    func.edge_arg_slice(then_target.args).hash(&mut h);
                    else_target.block.0.hash(&mut h);
                    func.edge_arg_slice(else_target.args).hash(&mut h);
                }
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    2u8.hash(&mut h);
                    discriminant.0.hash(&mut h);
                    for &(val, t) in cases {
                        val.hash(&mut h);
                        t.block.0.hash(&mut h);
                    }
                    otherwise.block.0.hash(&mut h);
                }
                Terminator::Return(rv) => {
                    3u8.hash(&mut h);
                    rv.hash(&mut h);
                }
                Terminator::Trap { reason } => {
                    4u8.hash(&mut h);
                    reason.hash(&mut h);
                }
                Terminator::Unreachable => {
                    5u8.hash(&mut h);
                }
            }
        }

        Self {
            param_modes: func.abi.args.clone(),
            param_sizes,
            ret_mode: func.abi.ret,
            ret_size,
            calling_conv: func.calling_conv,
            normalized_ir_hash: h.finish(),
        }
    }
}

/// Recorded dependency closure for F14 soundness (Issue #24 P0.4).
///
/// Every layout query, niche/enum layout query, and callee summary read during
/// compilation is automatically recorded here and hashed into `CacheKey`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryDeps {
    pub layout_queries: Vec<(u32, Option<SizeAlign>)>,
    pub field_offset_queries: Vec<(u32, Option<u32>, u32, u64)>,
    pub callee_summaries: Vec<(String, u64)>,
}

/// Controlled oracle wrapper enforcing that all layout & summary reads register into `QueryDeps`.
pub struct TrackedQueryOracle<'a> {
    types: &'a RecordedTypes,
    summaries: &'a HashMap<String, FunctionSummary>,
    deps: RefCell<QueryDeps>,
}

impl<'a> TrackedQueryOracle<'a> {
    pub fn new(types: &'a RecordedTypes, summaries: &'a HashMap<String, FunctionSummary>) -> Self {
        Self {
            types,
            summaries,
            deps: RefCell::new(QueryDeps::default()),
        }
    }

    pub fn size_align(&self, ty: TyId) -> Option<SizeAlign> {
        let ans = self.types.size_align(ty);
        self.deps.borrow_mut().layout_queries.push((ty.0, ans));
        ans
    }

    pub fn shape(&self, ty: TyId) -> &TypeShape {
        self.types.shape(ty)
    }

    pub fn field_offset(&self, ty: TyId, variant: Option<u32>, field: u32) -> u64 {
        let off = self
            .types
            .aggregates
            .get(&ty)
            .and_then(|agg| {
                if let Some(v) = variant {
                    agg.variants.get(v as usize)?.get(field as usize)
                } else {
                    agg.fields.get(field as usize)
                }
            })
            .map_or(u64::from(field) * 8, |fl| fl.offset);
        self.deps
            .borrow_mut()
            .field_offset_queries
            .push((ty.0, variant, field, off));
        off
    }

    pub fn callee_summary(&self, symbol: &str) -> Option<&'a FunctionSummary> {
        let sum = self.summaries.get(symbol);
        let fp = sum.map_or(0, |s| s.fingerprint);
        self.deps
            .borrow_mut()
            .callee_summaries
            .push((symbol.to_owned(), fp));
        sum
    }

    pub fn finish_deps(self) -> QueryDeps {
        self.deps.into_inner()
    }
}

/// Closure-complete content-addressed cache key for one compiled function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CacheKey(pub u64);

impl CacheKey {
    pub fn compute(shape: &ShapeKey, deps: &QueryDeps, opt_enabled: bool) -> Self {
        let mut h = FxHasher::default();
        shape.hash(&mut h);
        opt_enabled.hash(&mut h);
        for &(ty, sa) in &deps.layout_queries {
            ty.hash(&mut h);
            sa.hash(&mut h);
        }
        for &(ty, var, field, off) in &deps.field_offset_queries {
            ty.hash(&mut h);
            var.hash(&mut h);
            field.hash(&mut h);
            off.hash(&mut h);
        }
        for (sym, fp) in &deps.callee_summaries {
            sym.hash(&mut h);
            fp.hash(&mut h);
        }
        Self(h.finish())
    }
}

/// Function-level content-addressed machine code cache with Shape Deduplication & Safe ICF.
#[derive(Clone, Debug, Default)]
pub struct CodeCache {
    entries: HashMap<CacheKey, EncodedFunction>,
    shape_canonical: HashMap<ShapeKey, String>,
    pub hits: u64,
    pub misses: u64,
    pub shape_dedups: u64,
}

impl CodeCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up compiled bytes by closure-complete `CacheKey`, cloning & re-naming to `symbol`.
    pub fn get(&mut self, key: CacheKey, symbol: &str) -> Option<EncodedFunction> {
        if let Some(cached) = self.entries.get(&key) {
            self.hits += 1;
            let mut out = cached.clone();
            out.symbol = symbol.to_owned();
            return Some(out);
        }
        self.misses += 1;
        None
    }

    /// Look up whether an identical layout-shape function was already compiled (Shape Polymorphism).
    pub fn find_shape_canonical(&mut self, shape: &ShapeKey) -> Option<&str> {
        if let Some(canon) = self.shape_canonical.get(shape) {
            self.shape_dedups += 1;
            Some(canon.as_str())
        } else {
            None
        }
    }

    pub fn insert(&mut self, key: CacheKey, shape: ShapeKey, encoded: EncodedFunction) {
        self.shape_canonical
            .entry(shape)
            .or_insert_with(|| encoded.symbol.clone());
        self.entries.insert(key, encoded);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Compute a Safe-ICF fingerprint of an encoded function's exact machine bytes + relocations.
pub fn safe_icf_fingerprint(encoded: &EncodedFunction) -> u64 {
    let mut h = FxHasher::default();
    encoded.bytes.hash(&mut h);
    encoded.align.hash(&mut h);
    for reloc in &encoded.relocations {
        reloc.offset.hash(&mut h);
        reloc.target.hash(&mut h);
        reloc.addend.hash(&mut h);
        reloc.kind.hash(&mut h);
    }
    h.finish()
}
