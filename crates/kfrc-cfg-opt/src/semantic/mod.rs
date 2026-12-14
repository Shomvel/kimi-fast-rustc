//! Unified Rust Semantic Lattice Engine (`kfrc-cfg-opt::semantic`).
//!
//! Single source of truth for Rust type validity facts (`SemanticVal` / `SemanticFacts`),
//! value-boundary seeding (`TypeValiditySeeder`), and dominator-scoped relations
//! (`DomRelationTable` / `SemanticQuery`).

pub mod dom_rel;
pub mod facts;

pub use dom_rel::{BlockRelations, DomRelationTable, SemanticQuery};
pub use facts::{SemanticFacts, SemanticVal};

use kfrc_body::{BinaryOp, ScalarValidity, TypeOracle, TypeShape};
use kfrc_cfg_ir::ir::{DomTree, Function, Opcode, ValueId, decode_binop};

/// Epoch-cacheable whole-function semantic analysis bundle (`SemanticVal` lattice +
/// lazily constructed `DomRelationTable`), consumed by mid-end passes via [`SemanticQuery`].
#[derive(Clone, Debug)]
pub struct SemanticAnalysis {
    pub vals: Vec<SemanticVal>,
    pub reachable_blocks: Vec<bool>,
    pub dom_rel: Option<DomRelationTable>,
    pub iterations: u32,
}

impl SemanticAnalysis {
    /// Construct from a solved [`crate::lattice::LatticeResult`], optionally building
    /// `DomRelationTable` (automatically skipped for trivial single-block functions).
    pub fn from_lattice(
        func: &Function,
        dom: Option<&DomTree>,
        lat: crate::lattice::LatticeResult,
        build_dom_rel: bool,
    ) -> Self {
        let dom_rel = if build_dom_rel && !DomRelationTable::should_skip(func) {
            if let Some(d) = dom {
                Some(DomRelationTable::build_with_vals(func, d, &lat.values))
            } else {
                let d = DomTree::build(func);
                Some(DomRelationTable::build_with_vals(func, &d, &lat.values))
            }
        } else {
            None
        };
        Self {
            vals: lat.values,
            reachable_blocks: lat.reachable_blocks,
            dom_rel,
            iterations: lat.iterations,
        }
    }

    /// Lazily populate `dom_rel` if not yet built and function is non-trivial.
    pub fn ensure_dom_rel(&mut self, func: &Function, dom: &DomTree) {
        if self.dom_rel.is_none() && !DomRelationTable::should_skip(func) {
            self.dom_rel = Some(DomRelationTable::build_with_vals(func, dom, &self.vals));
        }
    }

    /// Borrow a unified read-only [`SemanticQuery`] view over this analysis.
    #[inline]
    pub fn query<'a>(&'a self, func: &'a Function) -> SemanticQuery<'a> {
        SemanticQuery::new(func, &self.vals, self.dom_rel.as_ref())
    }
}

/// Unified boundary seeder (`TypeValiditySeeder`): derives sound Rust type validity facts
/// for `Param`, `Load`, Rust-ABI `Call`, `ExtractWord`/`Field` (`ScalarValidity::Pair`),
/// `SliceLen`, `BinaryOp::Cmp`, and `Discriminant`.
pub fn seed_value_facts(func: &Function, v: ValueId) -> Option<SemanticFacts> {
    if !v.is_valid() || v.index() >= func.num_insts() {
        return None;
    }
    let rec = func.inst(v);
    if rec.is_dead() {
        return None;
    }
    let ty = func.ty(v);
    if matches!(func.types.shape(ty), TypeShape::Float { .. }) {
        return None;
    }

    match rec.op {
        Opcode::SliceLen => {
            let src = ValueId(rec.a);
            let elem_sz = match func.types.shape(func.ty(src)) {
                TypeShape::Reference { pointee, .. }
                | TypeShape::RawPointer { pointee, .. }
                | TypeShape::PlaceAddress { pointee } => match func.types.shape(*pointee) {
                    TypeShape::Slice { element } => {
                        func.types.size_align(*element).map_or(1, |sa| sa.size)
                    }
                    TypeShape::Str => 1,
                    _ => 1,
                },
                _ => 1,
            };
            if elem_sz > 0 {
                let max_len = (i64::MAX as u64) / elem_sz;
                return Some(SemanticFacts::unsigned_range(0, max_len));
            }
            None
        }
        Opcode::BinOp if decode_binop(rec.aux) == BinaryOp::Cmp => {
            Some(SemanticFacts::ordering())
        }
        Opcode::ExtractWord | Opcode::Field => {
            let lane = rec.aux;
            if lane > 1 {
                return None;
            }
            let src = ValueId(rec.a);
            if !src.is_valid() || src.index() >= func.num_insts() {
                return None;
            }
            let src_ty = func.ty(src);
            if let Some(ScalarValidity::Pair { first, second, .. }) =
                func.types.scalar_validity(src_ty)
            {
                let range_opt = if lane == 0 { first } else { second };
                if let Some(vr) = range_opt {
                    let dst_bits = func.types.size_align(ty).map_or(0, |sa| sa.size * 8);
                    if dst_bits == u64::from(vr.bits()) {
                        let is_signed = !is_unsigned_valid_range_ty(func, ty, 4);
                        return Some(SemanticFacts::from_valid_range_typed(vr, is_signed));
                    }
                }
            }
            // Fat reference data pointer (`lane == 0`) inherits non-null + pointee alignment.
            if lane == 0
                && let TypeShape::Reference { pointee, .. } = func.types.shape(src_ty)
            {
                let align = match func.types.shape(*pointee) {
                    TypeShape::Slice { element } => {
                        func.types.size_align(*element).map_or(1, |sa| sa.align)
                    }
                    TypeShape::Str => 1,
                    _ => func.types.size_align(*pointee).map_or(1, |sa| sa.align),
                };
                return Some(SemanticFacts::non_null_ref(align, 0));
            }
            None
        }
        Opcode::Param => {
            let mut f = seed_from_ty(func, ty)?;
            if let Some(pi) = func.param_values.iter().position(|&p| p == v)
                && let Some(&db) = func.deref_args.get(pi)
                && db > f.deref_bytes
            {
                f.deref_bytes = db;
            }
            Some(f.normalize())
        }
        Opcode::Load | Opcode::Call => {
            // For extern "C" FFI calls (unmangled C symbols), do NOT assume Rust bool/enum narrowing.
            if rec.op == Opcode::Call
                && let Some(cdecl) = func.callees.get(rec.aux as usize)
                && !cdecl.symbol.starts_with("_R")
                && !cdecl.symbol.starts_with("_ZN")
            {
                return None;
            }
            seed_from_ty(func, ty)
        }
        Opcode::Discriminant => {
            let src = ValueId(rec.a);
            if src.is_valid() && src.index() < func.num_insts() {
                let src_ty = func.ty(src);
                if let Some(nv) = func.types.semantic().variant_count(src_ty)
                    && nv > 0
                    && func.types.enum_layout(src_ty).is_some_and(|el| {
                        matches!(el.encoding, kfrc_body::TagEncoding::Direct { .. })
                    })
                {
                    // Direct tag encodings may still have arbitrary explicit discriminants;
                    // use recorded ScalarValidity if present.
                    if let Some(ScalarValidity::Scalar(vr)) = func.types.scalar_validity(ty) {
                        let is_signed = !is_unsigned_valid_range_ty(func, ty, 4);
                        return Some(SemanticFacts::from_valid_range_typed(vr, is_signed));
                    }
                }
            }
            seed_from_ty(func, ty)
        }
        _ => None,
    }
}

/// L19: Returns `true` only when `ty` (or a transparent single-field wrapper around it)
/// has an unsigned scalar representation so `ScalarValidRange` can soundly project to
/// `ValueFact::UnsignedRange`.
pub fn is_unsigned_valid_range_ty(func: &Function, ty: kfrc_body::TyId, depth: u8) -> bool {
    match func.types.shape(ty) {
        TypeShape::Int { signed: false, .. }
        | TypeShape::Bool
        | TypeShape::Char
        | TypeShape::Reference { .. }
        | TypeShape::RawPointer { .. } => true,
        TypeShape::Int { signed: true, .. } | TypeShape::Float { .. } => false,
        _ if depth > 0 => {
            if let Some(layout) = func.types.aggregate(ty)
                && let Some(sa) = func.types.size_align(ty)
            {
                let mut non_zst = layout.fields.iter().filter(|f| {
                    func.types
                        .size_align(f.ty)
                        .is_some_and(|fsa| fsa.size > 0)
                });
                if let (Some(f0), None) = (non_zst.next(), non_zst.next())
                    && f0.offset == 0
                    && func.types.size_align(f0.ty).map(|s| s.size) == Some(sa.size)
                {
                    return is_unsigned_valid_range_ty(func, f0.ty, depth - 1);
                }
            }
            false
        }
        _ => false,
    }
}

/// Guaranteed alignment for safe Rust references `&T` / `&mut T` (and `&[T]` element alignment).
/// NEVER emitted for raw pointers (`*const T` / `*mut T`) or packed fields.
pub fn guaranteed_ref_align(func: &Function, ty: kfrc_body::TyId) -> u64 {
    let TypeShape::Reference { pointee, .. } = func.types.shape(ty) else {
        return 1;
    };
    let align = match func.types.shape(*pointee) {
        TypeShape::Slice { element } => func.types.size_align(*element).map_or(1, |sa| sa.align),
        TypeShape::Str => 1,
        _ => func.types.size_align(*pointee).map_or(1, |sa| sa.align),
    };
    if align >= 2 && align.is_power_of_two() {
        align
    } else {
        1
    }
}

/// Derive base `SemanticFacts` from a Rust `TyId` alone (used at value boundaries and widening).
pub fn seed_from_ty(func: &Function, ty: kfrc_body::TyId) -> Option<SemanticFacts> {
    let shape = func.types.shape(ty);
    if matches!(shape, TypeShape::Float { .. }) {
        return None;
    }
    if let TypeShape::Reference { pointee, .. } = shape
        && func.types.size_align(ty).is_some_and(|sa| sa.size == 8)
    {
        let align = guaranteed_ref_align(func, ty);
        let deref = func
            .types
            .size_align(*pointee)
            .map_or(0, |sa| u32::try_from(sa.size).unwrap_or(u32::MAX));
        return Some(SemanticFacts::non_null_ref(align, deref));
    }
    if let Some(ScalarValidity::Scalar(vr)) = func.types.scalar_validity(ty)
        && vr.bits() <= 64
        && !vr.is_full()
    {
        let is_signed = !is_unsigned_valid_range_ty(func, ty, 4);
        return Some(SemanticFacts::from_valid_range_typed(vr, is_signed));
    }
    if crate::util::is_thin_non_null_type(func, ty) {
        return Some(SemanticFacts::non_null_ref(1, 0));
    }
    match shape {
        TypeShape::Bool => Some(SemanticFacts::unsigned_range(0, 1)),
        TypeShape::Char => Some(SemanticFacts::unsigned_range(0, 0x0010_FFFF)),
        TypeShape::Int { width, signed } => {
            let bits = width.bits(64);
            if bits < 64 {
                if *signed {
                    let smin = -(1i64 << (bits - 1));
                    let smax = (1i64 << (bits - 1)) - 1;
                    Some(SemanticFacts::signed_range(smin, smax, bits as u8))
                } else {
                    Some(SemanticFacts::unsigned_range(0, (1u64 << bits) - 1))
                }
            } else {
                None
            }
        }
        _ => None,
    }
}
