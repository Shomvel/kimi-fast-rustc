//! Unified Rust Semantic Lattice Engine (`kfrc-cfg-opt::semantic`).
//!
//! Single source of truth for Rust type validity facts (`SemanticVal` / `SemanticFacts`),
//! value-boundary seeding (`TypeValiditySeeder`), and dominator-scoped relations
//! (`DomRelationTable` / `SemanticQuery`).

pub mod dom_rel;
pub mod facts;

pub use dom_rel::{BlockRelations, DomRelationTable, SemanticQuery, SpecLoadMode};
pub use facts::{SemanticFacts, SemanticVal};

use kfrc_body::{BinaryOp, ScalarValidity, TypeOracle, TypeShape};
use kfrc_cfg_ir::ir::{ConstData, DomTree, Function, Opcode, ValueFact, ValueId, decode_binop};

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

/// Array lengths are type constants. Only a *reference* proves that the
/// entire pointee fits within one object; raw metadata is any usize.
pub(crate) fn slice_len_facts(func: &Function, src: ValueId) -> Option<SemanticFacts> {
    let shape = func.types.shape(func.ty(src));
    let pointee = match shape {
        TypeShape::Array { length, .. } => return Some(SemanticFacts::constant(*length)),
        TypeShape::Reference { pointee, .. }
        | TypeShape::RawPointer { pointee, .. }
        | TypeShape::PlaceAddress { pointee } => *pointee,
        _ => return None,
    };
    let size = match func.types.shape(pointee) {
        TypeShape::Array { length, .. } => return Some(SemanticFacts::constant(*length)),
        _ if !matches!(shape, TypeShape::Reference { .. }) => return None,
        TypeShape::Slice { element } => func.types.size_align(*element)?.size,
        TypeShape::Str => 1,
        _ => return None,
    };
    Some(SemanticFacts::unsigned_range(
        0,
        (i64::MAX as u64).checked_div(size)?,
    ))
}

/// Field indices are logical, ExtractWord indices physical. Unknown layouts
/// cannot justify propagating a field's facts into a machine word.
fn projection_offset(func: &Function, v: ValueId) -> Option<u64> {
    let rec = func.inst(v);
    match rec.op {
        Opcode::SlicePtr => Some(0),
        Opcode::SliceLen => Some(8),
        Opcode::ExtractWord => Some(u64::from(rec.aux) * 8),
        Opcode::Field => field_offset(func, ValueId(rec.a), rec.aux, func.ty(v)),
        _ => None,
    }
}

pub(crate) fn field_offset(
    func: &Function,
    base: ValueId,
    field: u32,
    ty: kfrc_body::TyId,
) -> Option<u64> {
    let field = func
        .types
        .aggregate(func.ty(base))?
        .fields
        .get(field as usize)?;
    (func.types.size_align(field.ty)?.size == func.types.size_align(ty)?.size)
        .then_some(field.offset)
}

pub(crate) fn projection_word(func: &Function, v: ValueId) -> Option<usize> {
    let offset = projection_offset(func, v)?;
    if func.types.size_align(func.ty(v))?.size != 8 {
        return None;
    }
    match offset {
        0 => Some(0),
        8 => Some(1),
        _ => None,
    }
}

/// Read the two physical words of a constructor. Only fat pointers have
/// implicit data/metadata order; ordinary structs can reorder their fields.
pub(crate) fn pair_words(func: &Function, v: ValueId) -> Option<[ValueId; 2]> {
    let rec = func.inst(v);
    match rec.op {
        Opcode::MakeSlice | Opcode::PackWords => Some([ValueId(rec.a), ValueId(rec.b)]),
        Opcode::MakeAggregate if rec.b == 2 => {
            let fields = func.extra_slice(rec.a, rec.b);
            let mut words = [ValueId(fields[0]), ValueId(fields[1])];
            if !words.iter().all(|&w| func.types.size_align(func.ty(w)).is_some_and(|s| s.size == 8)) {
                return None;
            }
            let ty = func.ty(v);
            if let Some(agg) = func.types.aggregate(ty) {
                let [a, b] = agg.fields.as_slice() else { return None };
                if func.types.size_align(a.ty)?.size != 8 || func.types.size_align(b.ty)?.size != 8 {
                    return None;
                }
                match (a.offset, b.offset) {
                    (0, 8) => {}
                    (8, 0) => words.swap(0, 1),
                    _ => return None,
                }
            } else if !matches!(
                func.types.shape(ty),
                TypeShape::Reference { .. } | TypeShape::RawPointer { .. }
            ) || func.types.size_align(ty)?.size != 16
            {
                return None;
            }
            Some(words)
        }
        _ => None,
    }
}

fn projection_facts(func: &Function, v: ValueId) -> Option<SemanticFacts> {
    let rec = func.inst(v);
    let src = ValueId(rec.a);
    if !src.is_valid() || src.index() >= func.num_insts() {
        return None;
    }
    let src_ty = func.ty(src);
    let ty = func.ty(v);
    let offset = projection_offset(func, v)?;
    let size = func.types.size_align(ty)?.size;
    let validity = !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts");
    if offset == 0 && size == 8 && matches!(func.types.shape(src_ty), TypeShape::Reference { .. }) {
        let align = if validity {
            guaranteed_ref_align(func, src_ty)
        } else {
            1
        };
        return Some(SemanticFacts::non_null_ref(align, 0));
    }
    if !validity {
        return None;
    }
    let ScalarValidity::Pair {
        first,
        second,
        second_offset,
    } = func.types.scalar_validity(src_ty)?
    else {
        return None;
    };
    // A machine-word extraction can span both scalars of a packed
    // aggregate, even when a later consumer narrows the result.
    if rec.op == Opcode::ExtractWord && second_offset < 8 {
        return None;
    }
    let vr = if offset == 0 && size <= second_offset {
        first?
    } else if offset == second_offset {
        second?
    } else {
        return None;
    };
    if !(1..=8).contains(&size) || size * 8 != u64::from(vr.bits()) || vr.is_full() {
        return None;
    }
    Some(SemanticFacts::from_valid_range_typed(
        vr,
        !is_unsigned_valid_range_ty(func, ty, 4),
    ))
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
        Opcode::SliceLen => slice_len_facts(func, ValueId(rec.a)),
        Opcode::BinOp if decode_binop(rec.aux) == BinaryOp::Cmp => {
            Some(SemanticFacts::ordering())
        }
        Opcode::ExtractWord | Opcode::Field => projection_facts(func, v),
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
/// Delegates directly to [`kfrc_body::RecordedTypes::guaranteed_ref_align`].
#[inline]
pub fn guaranteed_ref_align(func: &Function, ty: kfrc_body::TyId) -> u64 {
    func.types.guaranteed_ref_align(ty)
}

/// Single value-level fact query unifying `vals[v]`, `seed_value_facts`, `Function::fact(v)`
/// (width-masked), and `Opcode::Const` (width-masked).
pub fn value_facts(func: &Function, vals: &[SemanticVal], v: ValueId) -> SemanticFacts {
    if !v.is_valid() || v.index() >= func.num_insts() {
        return SemanticFacts::UNCONSTRAINED;
    }
    if v.index() < vals.len() {
        return vals[v.index()].facts();
    }
    let width_mask = func
        .scalar_int_info(func.ty(v))
        .filter(|&(b, _)| b > 0 && b < 64)
        .map_or(u64::MAX, |(b, _)| (1u64 << b) - 1);
    let mut f = seed_value_facts(func, v).unwrap_or(SemanticFacts::UNCONSTRAINED);
    let ir_fact = match func.fact(v) {
        ValueFact::Const(c) => Some(SemanticFacts::constant(c & width_mask)),
        ValueFact::UnsignedRange { min, max } => Some(SemanticFacts::unsigned_range(min, max)),
        ValueFact::NonNull => Some(SemanticFacts::non_null_ref(1, 0)),
        ValueFact::KnownVariant(idx) => Some(SemanticFacts::variant(idx)),
        ValueFact::Unknown => None,
    };
    if let Some(irf) = ir_fact
        && let Some(m) = f.meet(irf)
    {
        f = m;
    }
    let rec = func.inst(v);
    if !rec.is_dead()
        && rec.op == Opcode::Const
        && let Some(ConstData::Scalar(s)) = func.consts.get(rec.aux as usize)
    {
        let cf = SemanticFacts::constant((*s as u64) & width_mask);
        f = f.meet(cf).unwrap_or(cf);
    }
    f
}

/// Single width-masked scalar constant lookup combining `vals[v]`, `Function::fact(v)`, and `Opcode::Const`.
#[inline]
pub fn const_u64_with_vals(func: &Function, vals: &[SemanticVal], v: ValueId) -> Option<u64> {
    if !v.is_valid() || v.index() >= func.num_insts() {
        return None;
    }
    let width_mask = func
        .scalar_int_info(func.ty(v))
        .filter(|&(b, _)| b > 0 && b < 64)
        .map_or(u64::MAX, |(b, _)| (1u64 << b) - 1);
    if v.index() < vals.len()
        && let Some(c) = vals[v.index()].as_const()
    {
        return Some(c & width_mask);
    }
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c & width_mask);
    }
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let Some(ConstData::Scalar(s)) = func.consts.get(rec.aux as usize)
    {
        return Some((*s as u64) & width_mask);
    }
    None
}

/// Derive base `SemanticFacts` from a Rust `TyId` alone (used at value boundaries and widening).
pub fn seed_from_ty(func: &Function, ty: kfrc_body::TyId) -> Option<SemanticFacts> {
    let shape = func.types.shape(ty);
    if matches!(shape, TypeShape::Float { .. }) {
        return None;
    }
    if matches!(shape, TypeShape::Reference { .. })
        && func.types.size_align(ty).is_some_and(|sa| sa.size == 8)
    {
        let align = func.types.guaranteed_ref_align(ty);
        let deref = func.types.ref_deref_bytes(ty);
        return Some(SemanticFacts::non_null_ref(align, deref));
    }
    if let Some(ScalarValidity::Scalar(vr)) = func.types.scalar_validity(ty)
        && vr.bits() <= 64
        && !vr.is_full()
    {
        let is_signed = !is_unsigned_valid_range_ty(func, ty, 4);
        return Some(SemanticFacts::from_valid_range_typed(vr, is_signed));
    }
    if func.types.is_thin_non_null(ty) {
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
