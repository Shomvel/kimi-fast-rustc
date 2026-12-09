//! Tracked query oracle (F14 closure), Layout-Shape polymorphism (`ShapeKey`),
//! function-level content-addressed `CodeCache`, and Safe ICF fingerprinting.

use std::cell::RefCell;
use std::hash::{Hash, Hasher};

use kfrc_body::fx_hash::{FxHasher, HashMap};
use kfrc_body::{EncodedFunction, PassMode, RecordedTypes, SizeAlign, TyId, TypeOracle, TypeShape};

use crate::ir::{CallingConv, Function, Opcode, Terminator};
use super::FunctionSummary;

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
    pub normalized_ir_hash_hi: u64,
}

impl ShapeKey {
    pub fn compute(func: &Function) -> Self {
        let param_sizes = func
            .param_tys
            .iter()
            .map(|&ty| func.types.size_align(ty))
            .collect();
        let ret_size = func.types.size_align(func.return_ty);

        // Hash the normalized IR structure independent of nominal ADT names or symbol name,
        // using two independent seeds (128-bit digest) AND hashing EVERY operand in exact order
        // (including Call/CallIndirect/extra-slice args and Switch edge arguments).
        let mut h = FxHasher::default();
        let mut h2 = std::collections::hash_map::DefaultHasher::new();
        macro_rules! feed {
            ($x:expr) => {{
                let v = $x;
                v.hash(&mut h);
                v.hash(&mut h2);
            }};
        }
        feed!(func.calling_conv);
        func.abi.hash(&mut h);
        func.abi.hash(&mut h2);
        func.target_features.hash(&mut h);
        func.target_features.hash(&mut h2);
        feed!(func.blocks.len());
        feed!(func.slots.len());
        for slot in &func.slots {
            feed!(slot.size);
            feed!(slot.align);
            feed!(slot.alias.0);
        }
        for block in &func.blocks {
            feed!(block.params.len());
            for &pv in &block.params {
                feed!(pv.0);
                if let Some(sa) = func.types.size_align(func.ty(pv)) {
                    feed!(sa);
                }
                if let Some(bits) = func.vec_width_bits(func.ty(pv)) {
                    feed!(3u8);
                    feed!(bits);
                } else if let Some((bits, signed)) = func.scalar_int_info(func.ty(pv)) {
                    feed!(1u8);
                    feed!(bits);
                    feed!(signed);
                } else if let TypeShape::Float { bits } = func.types.shape(func.ty(pv)) {
                    feed!(2u8);
                    feed!(*bits);
                } else {
                    feed!(0u8);
                }
            }
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                feed!(v.0);
                feed!(rec.op as u8);
                feed!(rec.flags);
                feed!(rec.alias.0);
                match rec.op {
                    Opcode::Const => {
                        match &func.consts[rec.aux as usize] {
                            crate::ir::ConstData::SymbolAddress { symbol, addend } => {
                                0x5Au8.hash(&mut h);
                                0x5Au8.hash(&mut h2);
                                func.symbols[symbol.index()].hash(&mut h);
                                func.symbols[symbol.index()].hash(&mut h2);
                                addend.hash(&mut h);
                                addend.hash(&mut h2);
                            }
                            other => {
                                other.hash(&mut h);
                                other.hash(&mut h2);
                            }
                        }
                    }
                    Opcode::Call => {
                        let callee = &func.callees[rec.aux as usize];
                        callee.symbol.hash(&mut h);
                        callee.symbol.hash(&mut h2);
                        callee.abi.hash(&mut h);
                        callee.abi.hash(&mut h2);
                        feed!(callee.calling_conv);
                        feed!(callee.atomic_kind);
                        let args = func.extra_slice(rec.a, rec.b);
                        feed!(args.len());
                        for &arg in args {
                            feed!(arg);
                        }
                    }
                    Opcode::IntIntrinsic => {
                        if let Some(intr) = func.intrinsics.get(rec.aux as usize) {
                            intr.hash(&mut h);
                            intr.hash(&mut h2);
                        } else {
                            feed!(rec.aux);
                        }
                        let args = func.extra_slice(rec.a, rec.b);
                        feed!(args.len());
                        for &arg in args {
                            feed!(arg);
                        }
                    }
                    Opcode::CallIndirect => {
                        if let Some(abi) = func.indirect_abis.get(rec.aux as usize) {
                            abi.hash(&mut h);
                            abi.hash(&mut h2);
                        } else {
                            feed!(rec.aux);
                        }
                        let args = func.extra_slice(rec.a, rec.b);
                        feed!(args.len());
                        for &arg in args {
                            feed!(arg);
                        }
                    }
                    Opcode::InlineAsm => {
                        if let Some(asm) = func.inline_asms.get(rec.aux as usize) {
                            asm.hash(&mut h);
                            asm.hash(&mut h2);
                        } else {
                            feed!(rec.aux);
                        }
                        let args = func.extra_slice(rec.a, rec.b);
                        feed!(args.len());
                        for &arg in args {
                            feed!(arg);
                        }
                    }
                    Opcode::SymbolAddr | Opcode::TlsAddr => {
                        func.symbols[rec.aux as usize].hash(&mut h);
                        func.symbols[rec.aux as usize].hash(&mut h2);
                    }
                    op if op.uses_extra_slice() => {
                        feed!(rec.aux);
                        let args = func.extra_slice(rec.a, rec.b);
                        feed!(args.len());
                        for &arg in args {
                            feed!(arg);
                        }
                    }
                    _ => {
                        feed!(rec.aux);
                        feed!(rec.a);
                        feed!(rec.b);
                    }
                }
                if let Some(sa) = func.types.size_align(func.ty(v)) {
                    feed!(sa);
                }
                if let Some(bits) = func.vec_width_bits(func.ty(v)) {
                    feed!(3u8);
                    feed!(bits);
                } else if let Some((bits, signed)) = func.scalar_int_info(func.ty(v)) {
                    feed!(1u8);
                    feed!(bits);
                    feed!(signed);
                } else if let TypeShape::Float { bits } = func.types.shape(func.ty(v)) {
                    feed!(2u8);
                    feed!(*bits);
                } else {
                    feed!(0u8);
                }
            }
            match &block.term {
                Terminator::Goto(t) => {
                    feed!(0u8);
                    feed!(t.block.0);
                    let ea = func.edge_arg_slice(t.args);
                    ea.hash(&mut h);
                    ea.hash(&mut h2);
                }
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => {
                    feed!(1u8);
                    feed!(cond.0);
                    feed!(then_target.block.0);
                    let ta = func.edge_arg_slice(then_target.args);
                    ta.hash(&mut h);
                    ta.hash(&mut h2);
                    feed!(else_target.block.0);
                    let ea = func.edge_arg_slice(else_target.args);
                    ea.hash(&mut h);
                    ea.hash(&mut h2);
                }
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    feed!(2u8);
                    feed!(discriminant.0);
                    feed!(cases.len());
                    for &(val, t) in cases {
                        feed!(val);
                        feed!(t.block.0);
                        let ca = func.edge_arg_slice(t.args);
                        ca.hash(&mut h);
                        ca.hash(&mut h2);
                    }
                    feed!(otherwise.block.0);
                    let oa = func.edge_arg_slice(otherwise.args);
                    oa.hash(&mut h);
                    oa.hash(&mut h2);
                }
                Terminator::Return(rv) => {
                    feed!(3u8);
                    rv.hash(&mut h);
                    rv.hash(&mut h2);
                }
                Terminator::Trap { reason } => {
                    feed!(4u8);
                    reason.hash(&mut h);
                    reason.hash(&mut h2);
                }
                Terminator::Unreachable => {
                    feed!(5u8);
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
            normalized_ir_hash_hi: h2.finish(),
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

    pub fn field_offset(&self, ty: TyId, variant: Option<u32>, field: u32) -> u64 {
        let off = self
            .types
            
            .aggregate(ty)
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
}

impl CodeCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up compiled bytes by closure-complete `CacheKey`, cloning & re-naming to `symbol`.
    pub fn get(&mut self, key: CacheKey, symbol: &str) -> Option<EncodedFunction> {
        if let Some(cached) = self.entries.get(&key) {
            let mut out = cached.clone();
            out.symbol = symbol.to_owned();
            return Some(out);
        }
        None
    }

    /// Look up whether an identical layout-shape function was already compiled (Shape Polymorphism).
    pub fn find_shape_canonical(&mut self, shape: &ShapeKey) -> Option<&str> {
        self.shape_canonical.get(shape).map(String::as_str)
    }

    pub fn insert(&mut self, key: CacheKey, shape: ShapeKey, encoded: EncodedFunction) {
        self.shape_canonical
            .entry(shape)
            .or_insert_with(|| encoded.symbol.clone());
        self.entries.insert(key, encoded);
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

