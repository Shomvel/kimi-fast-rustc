//! Record Rust type shapes and rustc's target layout answers.

use super::{Converter, convert_mutability};
use kfrc_body::{
    AggregateLayout, FieldLayout, IntegerWidth, Mutability, SizeAlign, TyId, TypeShape,
};
use rustc_middle::ty::layout::PrimitiveExt;
use rustc_middle::ty::{self, Ty, TyCtxt, TypingEnv};

/// Pre-computed crate-wide layout & semantic metadata for one `Ty<'tcx>`.
/// Avoids repeating `tcx.layout_of`, `inhabited_predicate`, `LayoutCx`, and `enum_description`
/// for common types (`&[u8]`, `Option<usize>`, `Result`, `Formatter`, `NonNull`) across functions.
#[derive(Clone)]
pub(super) struct CachedTyRecord<'tcx> {
    pub(super) layout: Option<SizeAlign>,
    pub(super) scalar_validity: Option<kfrc_body::ScalarValidity>,
    pub(super) is_freeze: bool,
    pub(super) is_unpin: bool,
    pub(super) is_unsafe_cell: bool,
    pub(super) field_freeze_mask: u64,
    pub(super) field_permissions: Option<Vec<kfrc_body::FieldPerm>>,
    pub(super) is_ordering: bool,
    pub(super) result_err: Option<u32>,
    pub(super) maybe_uninit_inner: Option<Ty<'tcx>>,
    pub(super) semantic_inhabited_variants: Option<Vec<u32>>,
    pub(super) is_unsized: bool,
    pub(super) is_thin_unsized: bool,
    pub(super) static_slice_tail: Option<u32>,
    pub(super) vector: Option<(Ty<'tcx>, u32)>,
    pub(super) union_fields: Option<Vec<(Ty<'tcx>, u64)>>,
    pub(super) agg_fields: Vec<(Ty<'tcx>, u64)>,
    pub(super) agg_variants: Vec<Vec<(Ty<'tcx>, u64)>>,
    pub(super) record_agg: bool,
    pub(super) abi_pair: Option<[(Ty<'tcx>, u64); 2]>,
    pub(super) semantic_enum_discs: Option<Vec<u128>>,
    pub(super) enum_tag: Option<(Ty<'tcx>, u64)>,
    pub(super) enum_encoding: Option<kfrc_body::TagEncoding>,
}

fn compute_ty_record<'tcx>(tcx: TyCtxt<'tcx>, ty: Ty<'tcx>) -> CachedTyRecord<'tcx> {
    let typing_env = TypingEnv::fully_monomorphized();
    let rust_layout = tcx.layout_of(typing_env.as_query_input(ty)).ok();
    let layout = rust_layout.filter(|l| l.is_sized()).map(|l| SizeAlign {
        size: l.size.bytes(),
        align: l.align.abi.bytes(),
    });
    let is_freeze = ty.is_freeze(tcx, typing_env);
    let is_unpin = ty.is_unpin(tcx, typing_env);
    let is_unsafe_cell = matches!(
        ty.kind(),
        ty::Adt(def, _) if tcx.lang_items().unsafe_cell_type() == Some(def.did())
    );
    let mut field_freeze_mask = 0u64;
    if !is_freeze && !is_unsafe_cell {
        match ty.kind() {
            ty::Adt(def, args) if def.is_struct() => {
                for (i, f) in def.non_enum_variant().fields.iter().enumerate().take(64) {
                    if f.ty(tcx, args).is_freeze(tcx, typing_env) {
                        field_freeze_mask |= 1u64 << i;
                    }
                }
            }
            ty::Tuple(fields) => {
                for (i, fty) in fields.iter().enumerate().take(64) {
                    if fty.is_freeze(tcx, typing_env) {
                        field_freeze_mask |= 1u64 << i;
                    }
                }
            }
            _ => {}
        }
    }
    let field_permissions = match ty.kind() {
        ty::Adt(def, args) if def.is_struct() => {
            let perms: Vec<kfrc_body::FieldPerm> = def
                .non_enum_variant()
                .fields
                .iter()
                .map(|f| {
                    let fty = f.ty(tcx, args);
                    match fty.kind() {
                        ty::Ref(_, inner, ty::Mutability::Not)
                            if inner.is_freeze(tcx, typing_env) =>
                        {
                            kfrc_body::FieldPerm::Frozen
                        }
                        ty::Ref(_, inner, ty::Mutability::Mut)
                            if inner.is_unpin(tcx, typing_env) =>
                        {
                            kfrc_body::FieldPerm::Unique
                        }
                        ty::Adt(fdef, fargs)
                            if tcx.lang_items().owned_box() == Some(fdef.did()) =>
                        {
                            let inner = fargs.type_at(0);
                            let is_global_alloc = fargs.len() < 2
                                || crate::type_identity::name(tcx, fargs.type_at(1))
                                    == "alloc::alloc::Global";
                            if is_global_alloc && inner.is_unpin(tcx, typing_env) {
                                kfrc_body::FieldPerm::Unique
                            } else {
                                kfrc_body::FieldPerm::None
                            }
                        }
                        _ => kfrc_body::FieldPerm::None,
                    }
                })
                .collect();
            if perms.iter().any(|&p| p != kfrc_body::FieldPerm::None) {
                Some(perms)
            } else {
                None
            }
        }
        _ => None,
    };
    let scalar_validity = if scalar_validity_identity_preserved(ty)
        && !matches!(ty.kind(), ty::Adt(def, _) if def.is_union())
    {
        rust_layout.and_then(|l| scalar_validity(tcx, l.backend_repr))
    } else {
        None
    };
    let result_err = match ty.kind() {
        ty::Adt(def, _) if def.is_enum()
            && tcx.is_diagnostic_item(rustc_span::sym::Result, def.did()) =>
            def.variants().iter_enumerated()
                .find(|(_, v)| v.name == rustc_span::sym::Err)
                .map(|(i, _)| i.as_u32()),
        _ => None,
    };
    let is_ordering = matches!(
        ty.kind(),
        ty::Adt(def, _) if tcx.lang_items().ordering_enum() == Some(def.did())
    );
    let maybe_uninit_inner = match ty.kind() {
        ty::Adt(def, args) if tcx.lang_items().maybe_uninit() == Some(def.did()) => {
            Some(args.type_at(0))
        }
        _ => None,
    };
    let semantic_inhabited_variants = match ty.kind() {
        ty::Adt(def, args) if def.is_enum() => Some(
            def.variants()
                .iter_enumerated()
                .filter_map(|(index, variant)| {
                    variant
                        .inhabited_predicate(tcx, *def)
                        .instantiate(tcx, args)
                        .apply_ignore_module(tcx, TypingEnv::fully_monomorphized())
                        .then_some(index.as_u32())
                })
                .collect(),
        ),
        _ => None,
    };

    let mut is_unsized = false;
    let mut is_thin_unsized = false;
    let mut static_slice_tail = None;
    let mut vector = None;
    let mut union_fields = None;
    let mut agg_fields = Vec::new();
    let mut agg_variants = Vec::new();
    let mut record_agg = false;
    let mut abi_pair = None;
    let mut semantic_enum_discs = None;
    let mut enum_tag = None;
    let mut enum_encoding = None;

    if let Some(rl) = rust_layout {
        if !rl.is_sized() {
            is_unsized = true;
            if matches!(structural_tail(tcx, ty).kind(), ty::Foreign(_)) {
                is_thin_unsized = true;
            }
            if let ty::Adt(def, _) = ty.kind()
                && def.is_struct()
                && has_static_slice_tail(tcx, ty)
            {
                static_slice_tail = Some((def.non_enum_variant().fields.len() - 1) as u32);
            }
        }
        if let rustc_abi::BackendRepr::SimdVector { element, count } = rl.backend_repr {
            let elem_ty = element.primitive().to_ty(tcx);
            let lanes = u32::try_from(count)
                .unwrap_or_else(|_| tcx.dcx().fatal("kfrc: SIMD lane count exceeds u32"));
            vector = Some((elem_ty, lanes));
        }
        let cx = rustc_middle::ty::layout::LayoutCx::new(tcx, TypingEnv::fully_monomorphized());
        match ty.kind() {
            ty::Tuple(..) | ty::Closure(..) => {
                for index in 0..rl.fields.count() {
                    let field = rl.field(&cx, index);
                    agg_fields.push((field.ty, rl.fields.offset(index).bytes()));
                }
            }
            ty::Adt(def, _) if def.is_union() => {
                let mut fields = Vec::with_capacity(rl.fields.count());
                for index in 0..rl.fields.count() {
                    let field = rl.field(&cx, index);
                    fields.push((field.ty, rl.fields.offset(index).bytes()));
                }
                union_fields = Some(fields);
            }
            ty::Adt(def, _) => {
                for (variant, _) in def.variants().iter_enumerated() {
                    let variant_layout = rl.for_variant(&cx, variant);
                    let mut fields = Vec::with_capacity(variant_layout.fields.count());
                    for index in 0..variant_layout.fields.count() {
                        let field = variant_layout.field(&cx, index);
                        fields.push((field.ty, variant_layout.fields.offset(index).bytes()));
                    }
                    agg_variants.push(fields);
                }
                if def.is_struct() {
                    agg_fields = agg_variants[0].clone();
                }
            }
            ty::Ref(..) | ty::RawPtr(..) if rl.size.bytes() == 16 => {
                let ptr_ty = Ty::new_imm_ptr(tcx, tcx.types.unit);
                let meta_ty = rl.field(&cx, 1).ty;
                agg_fields.push((ptr_ty, rl.fields.offset(0).bytes()));
                agg_fields.push((meta_ty, rl.fields.offset(1).bytes()));
            }
            _ => {}
        }
        record_agg = !matches!(ty.kind(), ty::Adt(def, _) if def.is_union())
            && (!agg_fields.is_empty()
                || !agg_variants.is_empty()
                || matches!(ty.kind(), ty::Tuple(..) | ty::Closure(..) | ty::Adt(..)));
        if let rustc_abi::BackendRepr::ScalarPair(first, second) = rl.backend_repr {
            abi_pair = Some([
                (first.primitive().to_ty(tcx), 0),
                (
                    second.primitive().to_ty(tcx),
                    first.size(&tcx).align_to(second.align(&tcx).abi).bytes(),
                ),
            ]);
        }
        if let Some(description) = crate::enum_layout::enum_description(tcx, ty)
            .unwrap_or_else(|error| tcx.dcx().fatal(format!("kfrc enum layout: {error}")))
        {
            use crate::enum_layout::EnumEncoding;
            semantic_enum_discs = Some(description.discriminants.clone());
            enum_tag = description.tag.map(|tag| (tag.ty, tag.offset));
            enum_encoding = Some(match description.encoding {
                EnumEncoding::Empty => kfrc_body::TagEncoding::Empty,
                EnumEncoding::Single { variant } => kfrc_body::TagEncoding::Single {
                    variant,
                    discriminant: description.discriminants[variant as usize],
                },
                EnumEncoding::Direct => kfrc_body::TagEncoding::Direct {
                    discriminants: description.discriminants,
                },
                EnumEncoding::Niche {
                    untagged_variant,
                    niche_variants,
                    niche_start,
                } => kfrc_body::TagEncoding::Niche {
                    untagged_variant,
                    niche_variants,
                    niche_start,
                },
            });
        }
    }

    CachedTyRecord {
        layout,
        scalar_validity,
        is_freeze,
        is_unpin,
        is_unsafe_cell,
        field_freeze_mask,
        field_permissions,
        is_ordering,
        result_err,
        maybe_uninit_inner,
        semantic_inhabited_variants,
        is_unsized,
        is_thin_unsized,
        static_slice_tail,
        vector,
        union_fields,
        agg_fields,
        agg_variants,
        record_agg,
        abi_pair,
        semantic_enum_discs,
        enum_tag,
        enum_encoding,
    }
}

impl<'tcx> Converter<'tcx> {
    pub(super) fn ty(&mut self, ty: Ty<'tcx>) -> TyId {
        if let Some(id) = self.types.get(&ty) {
            return *id;
        }
        let rec = {
            let mut cache = self.cache.borrow_mut();
            if let Some(existing) = cache.ty_records.get(&ty) {
                existing.clone()
            } else {
                let computed = compute_ty_record(self.tcx, ty);
                cache.ty_records.insert(ty, computed.clone());
                computed
            }
        };
        let shape = if let Some((elem_ty, lanes)) = rec.vector
            && rec.layout.is_some_and(|l| matches!(l.size, 16 | 32 | 64))
            && let Ok(lanes16) = u16::try_from(lanes)
        {
            let element = self.ty(elem_ty);
            TypeShape::Simd {
                element,
                lanes: lanes16,
                nominal: Some(crate::type_identity::name(self.tcx, ty)),
            }
        } else {
            match ty.kind() {
                ty::Bool => TypeShape::Bool,
                ty::Char => TypeShape::Char,
                ty::Int(int) => TypeShape::Int {
                    width: integer_width(int.bit_width()),
                    signed: true,
                },
                ty::Uint(uint) => TypeShape::Int {
                    width: integer_width(uint.bit_width()),
                    signed: false,
                },
                ty::Float(float) => TypeShape::Float {
                    bits: float.bit_width() as u8,
                },
                ty::Tuple(elements) if elements.is_empty() => TypeShape::Unit,
                ty::Tuple(elements) => {
                    TypeShape::Tuple(elements.iter().map(|element| self.ty(element)).collect())
                }
                ty::Array(element, length) => TypeShape::Array {
                    element: self.ty(*element),
                    length: length.try_to_target_usize(self.tcx).unwrap_or_else(|| {
                        self.tcx.dcx().fatal(format!(
                            "kfrc: array type `{ty}` has no monomorphic target length"
                        ))
                    }),
                },
                ty::Slice(element) => TypeShape::Slice {
                    element: self.ty(*element),
                },
                ty::Str => TypeShape::Str,
                ty::Never => TypeShape::Never,
                ty::Ref(_, pointee, mutability) => TypeShape::Reference {
                    mutability: convert_mutability(*mutability),
                    pointee: self.ty(*pointee),
                },
                ty::RawPtr(pointee, mutability) => TypeShape::RawPointer {
                    mutability: convert_mutability(*mutability),
                    pointee: self.ty(*pointee),
                },
                ty::Adt(..) | ty::Closure(..) => TypeShape::Adt {
                    name: crate::type_identity::name(self.tcx, ty),
                },
                ty::FnPtr(..) => TypeShape::RawPointer {
                    mutability: Mutability::Not,
                    pointee: self.ty(self.tcx.types.unit),
                },
                ty::FnDef(..) => TypeShape::FunctionItem {
                    name: crate::type_identity::name(self.tcx, ty),
                },
                _ => TypeShape::Other {
                    name: crate::type_identity::name(self.tcx, ty),
                },
            }
        };
        let id = self.builder.types().intern(shape, rec.layout);
        // Intern before traversing fields: recursive ADTs can point back to
        // this type through a reference or a Box.
        self.types.insert(ty, id);
        if let Some(validity) = rec.scalar_validity {
            self.builder.types().record_scalar_validity(id, validity);
        }
        if rec.is_freeze {
            self.builder.types().record_freeze(id);
        }
        if rec.is_unpin {
            self.builder.types().record_unpin(id);
        }
        if rec.is_unsafe_cell {
            self.builder.types().record_unsafe_cell(id);
        }
        if rec.field_freeze_mask != 0 {
            self.builder
                .types()
                .record_field_freeze_mask(id, rec.field_freeze_mask);
        }
        if let Some(perms) = rec.field_permissions {
            self.builder.types().record_field_permissions(id, perms);
        }
        if let Some(err) = rec.result_err {
            self.builder.types().record_result_err(id, err);
        }
        if rec.is_ordering {
            self.builder.types().record_ordering(id);
        }
        if let Some(inner_ty) = rec.maybe_uninit_inner {
            let inner = self.ty(inner_ty);
            self.builder.types().record_maybe_uninit(id, inner);
        }
        if let Some(variants) = rec.semantic_inhabited_variants {
            self.builder
                .types()
                .record_semantic_inhabited_variants(id, variants);
        }
        if rec.is_unsized {
            self.builder.types().record_unsized(id);
            if rec.is_thin_unsized {
                self.builder.types().record_thin_unsized(id);
            }
            if let Some(tail) = rec.static_slice_tail {
                self.builder.types().record_static_slice_tail(id, tail);
            }
        }
        if let Some((elem_ty, lanes)) = rec.vector {
            let element = self.ty(elem_ty);
            self.builder
                .types()
                .record_vector(id, kfrc_body::VectorLayout { element, lanes });
        }
        if let Some(ufields) = rec.union_fields {
            let fields = ufields
                .into_iter()
                .map(|(fty, offset)| FieldLayout {
                    ty: self.ty(fty),
                    offset,
                })
                .collect();
            self.builder.types().record_union(id, fields);
        }
        if rec.record_agg {
            let fields = rec
                .agg_fields
                .into_iter()
                .map(|(fty, offset)| FieldLayout {
                    ty: self.ty(fty),
                    offset,
                })
                .collect();
            let variants = rec
                .agg_variants
                .into_iter()
                .map(|vf| {
                    vf.into_iter()
                        .map(|(fty, offset)| FieldLayout {
                            ty: self.ty(fty),
                            offset,
                        })
                        .collect()
                })
                .collect();
            self.builder
                .types()
                .record_aggregate(id, AggregateLayout { fields, variants });
        }
        if let Some([(t0, o0), (t1, o1)]) = rec.abi_pair {
            let fields = [
                FieldLayout {
                    ty: self.ty(t0),
                    offset: o0,
                },
                FieldLayout {
                    ty: self.ty(t1),
                    offset: o1,
                },
            ];
            self.builder.types().record_abi_pair(id, fields);
        }
        if let Some(discs) = rec.semantic_enum_discs {
            self.builder.types().record_semantic_enum(id, discs);
        }
        if let Some(encoding) = rec.enum_encoding {
            let tag = rec.enum_tag.map(|(tty, offset)| FieldLayout {
                ty: self.ty(tty),
                offset,
            });
            self.builder
                .types()
                .enums
                .insert(id, kfrc_body::EnumLayout { tag, encoding });
        }
        id
    }
}

fn integer_width(bits: Option<u64>) -> IntegerWidth {
    match bits {
        Some(8) => IntegerWidth::W8,
        Some(16) => IntegerWidth::W16,
        Some(32) => IntegerWidth::W32,
        Some(64) => IntegerWidth::W64,
        Some(128) => IntegerWidth::W128,
        _ => IntegerWidth::Pointer,
    }
}

/// FnPtr currently uses the same structural TyId as nullable `*const ()`.
/// Its nonnull validity cannot be attached to that erased identity, including
/// when a tuple/array exposes the same erasure in its own scalar lanes.
/// Nominal ADTs/closures/opaque types keep the complete native-type fingerprint.
/// Pointer/reference validity describes the pointer itself, not its pointee.
pub(super) fn scalar_validity_identity_preserved(ty: Ty<'_>) -> bool {
    match ty.kind() {
        ty::FnPtr(..) => false,
        ty::Tuple(fields) => fields.iter().all(scalar_validity_identity_preserved),
        ty::Array(element, _) => scalar_validity_identity_preserved(*element),
        _ => true,
    }
}

/// Keep lane constraints on the nominal type, never on its primitive ABI TyId.
pub(super) fn scalar_validity(
    tcx: ty::TyCtxt<'_>,
    repr: rustc_abi::BackendRepr,
) -> Option<kfrc_body::ScalarValidity> {
    use kfrc_body::{ScalarValidRange, ScalarValidity};
    use rustc_abi::{BackendRepr, Scalar};
    let restricted = |scalar: Scalar| {
        let Scalar::Initialized { valid_range, .. } = scalar else { return None };
        let bits = u8::try_from(scalar.size(&tcx).bits()).ok()?;
        let range = ScalarValidRange::new(bits, valid_range.start, valid_range.end)?;
        (!range.is_full()).then_some(range)
    };
    match repr {
        BackendRepr::Scalar(scalar) => restricted(scalar).map(ScalarValidity::Scalar),
        BackendRepr::ScalarPair(first, second) => {
            let first_range = restricted(first);
            let second_range = restricted(second);
            (first_range.is_some() || second_range.is_some()).then_some(ScalarValidity::Pair {
                first: first_range,
                second: second_range,
                second_offset: first.size(&tcx).align_to(second.align(&tcx).abi).bytes(),
            })
        }
        _ => None,
    }
}

/// Slice/str tails have target-static alignment and propagate usize metadata.
/// A dyn tail can require runtime alignment and is deliberately not certified.
fn has_static_slice_tail<'tcx>(tcx: ty::TyCtxt<'tcx>, tail: Ty<'tcx>) -> bool {
    matches!(structural_tail(tcx, tail).kind(), ty::Slice(_) | ty::Str)
}

pub(super) fn structural_tail<'tcx>(tcx: ty::TyCtxt<'tcx>, mut tail: Ty<'tcx>) -> Ty<'tcx> {
    loop {
        match tail.kind() {
            ty::Adt(def, args) if def.is_struct() => {
                let Some(field) = def.non_enum_variant().fields.iter().last() else {
                    return tail;
                };
                tail = tcx.normalize_erasing_regions(
                    TypingEnv::fully_monomorphized(),
                    field.ty(tcx, args),
                );
            }
            ty::Tuple(fields) => {
                let Some(last) = fields.last() else {
                    return tail;
                };
                tail = tcx.normalize_erasing_regions(TypingEnv::fully_monomorphized(), *last);
            }
            _ => return tail,
        }
    }
}
