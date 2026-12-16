//! The only way the middle and back end ask questions about types.
//!
//! The PoC implements it on top of rustc's `TyCtxt` (layout and ABI answers
//! are rustc's own, so mixed linking with rustc-compiled std is sound); the
//! product implements it on kfrc's front end.

use crate::fx_hash::{HashMap, HashSet};
use crate::types::{IntegerWidth, Mutability, TyId, TypeShape, TypeTable};
use crate::{ScalarValidRange, ScalarValidity};

/// How one argument or the return value crosses a call, named after
/// rustc's `PassMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PassMode {
    /// Zero-sized: not passed at all.
    Ignore,
    /// One type-inferred integer lane. Synthetic declarations retain the
    /// historical signedness-based extension; producers with narrow scalar
    /// ABI information use `DirectScalar` instead.
    Direct,
    /// One producer-specified integer scalar. Its ABI width can differ from
    /// the Rust storage width (in particular, a bool is an i1 in the ABI).
    DirectScalar(ScalarAbi),
    /// Two type-inferred lanes (`&[T]`, synthetic `(i64, bool)` declarations).
    Pair,
    /// Two producer-specified scalars, in the oracle's ScalarPair field order.
    ScalarPair([ScalarAbi; 2]),
    /// One SIMD register selected by the producer's actual function ABI.
    Vector { bytes: u8 },
    /// Bit-cast into at most two eightbytes.
    Cast(CastAbi),
    /// Passed by pointer.
    Indirect,
    /// C ABI by-value memory argument; not implemented by this PoC.
    IndirectOnStack,
}

/// The exact integer register representation selected by the producer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CastAbi {
    pub size: u64,
    pub lanes: [Option<CastLane>; 2],
    pub consecutive: bool,
    pub pad_i32: bool,
    pub extension: CastExtension,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CastLane {
    pub offset: u64,
    /// Physical register lane width in bytes, including partial integer types.
    pub bytes: u8,
    /// True when this lane travels in a floating-point (XMM) register.
    pub is_float: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CastExtension {
    None,
    Zero,
    Sign,
}

/// Source scalar width, kind, and extension obligation at a call boundary.
/// These are ABI facts, not Rust signedness or a promise about a whole machine
/// word. The supported x86-64 System V target extends narrow integer arguments
/// and results to different extents; each machine backend selects that transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScalarAbi {
    pub bits: u8,
    pub extension: CastExtension,
    pub is_float: bool,
}

impl ScalarAbi {
    pub fn is_supported(self) -> bool {
        if self.is_float {
            matches!(self.bits, 32 | 64) && self.extension == CastExtension::None
        } else {
            matches!(self.bits, 1 | 8 | 16 | 32 | 64 | 128)
                && (self.bits != 1 || self.extension == CastExtension::Zero)
        }
    }

    /// Integer storage still occupies complete bytes, independently of the
    /// source ABI type. A Boolean's one defined bit has zero extension.
    pub fn storage_bits(self) -> u8 {
        self.bits.max(8)
    }
}

impl PassMode {
    /// Transport shape only. ABI equality must still compare the full mode,
    /// including producer attributes.
    pub fn is_direct(self) -> bool {
        matches!(self, Self::Direct | Self::DirectScalar(_))
    }

    pub fn is_pair(self) -> bool {
        matches!(self, Self::Pair | Self::ScalarPair(_))
    }

    pub fn scalar_abis(&self) -> &[ScalarAbi] {
        match self {
            Self::DirectScalar(scalar) => std::slice::from_ref(scalar),
            Self::ScalarPair(scalars) => scalars,
            _ => &[],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SizeAlign {
    pub size: u64,
    pub align: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldLayout {
    pub ty: TyId,
    pub offset: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AggregateLayout {
    pub fields: Vec<FieldLayout>,
    pub variants: Vec<Vec<FieldLayout>>,
}

/// Logical aggregate members, independent of offsets, padding and ABI lanes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SemanticAggregate {
    pub fields: Vec<TyId>,
    pub variants: Vec<Vec<TyId>>,
}

/// A semantic-only view. Consumers of this view cannot query size, alignment,
/// offsets, tag encodings or calling conventions.
#[derive(Clone, Copy)]
pub struct SemanticTypes<'a> {
    types: &'a RecordedTypes,
}

impl SemanticTypes<'_> {
    #[inline]
    pub fn shape(&self, ty: TyId) -> &TypeShape {
        self.types.shape(ty)
    }

    /// Producer-authenticated Rust MaybeUninit identity, never a name heuristic.
    pub fn maybe_uninit_inner(&self, ty: TyId) -> Option<TyId> {
        if let Some(base) = self.types.base_for(ty)
            && let Some(inner) = base.maybe_uninit.get(&ty).copied()
        {
            return Some(inner);
        }
        self.types.maybe_uninit.get(&ty).copied()
    }

    /// Sizedness is a source fact, not absence of a physical layout in R.
    pub fn is_unsized(&self, ty: TyId) -> bool {
        if matches!(self.shape(ty), TypeShape::Slice { .. } | TypeShape::Str) {
            return true;
        }
        if let Some(base) = self.types.base_for(ty)
            && base.unsized_types.contains(&ty)
        {
            return true;
        }
        self.types.unsized_types.contains(&ty)
    }

    /// Extern types (and their struct tails) are unsized with unit metadata.
    pub fn is_thin_unsized(&self, ty: TyId) -> bool {
        if let Some(base) = self.types.base_for(ty)
            && base.thin_unsized.contains(&ty)
        {
            return true;
        }
        self.types.thin_unsized.contains(&ty)
    }

    pub fn requires_pointer_metadata(&self, ty: TyId) -> bool {
        self.is_unsized(ty) && !self.is_thin_unsized(ty)
    }

    /// A producer-verified struct tail with static offset and slice metadata.
    /// Dynamic-alignment tails such as dyn Trait do not carry this fact.
    pub fn static_slice_tail(&self, ty: TyId) -> Option<u32> {
        if let Some(base) = self.types.base_for(ty)
            && let Some(v) = base.static_slice_tails.get(&ty).copied()
        {
            return Some(v);
        }
        self.types.static_slice_tails.get(&ty).copied()
    }

    /// Index of Err for the producer-identified core::result::Result type.
    pub fn result_err(&self, ty: TyId) -> Option<u32> {
        self.types.base_for(ty).and_then(|b| b.result_err.get(&ty))
            .or_else(|| self.types.result_err.get(&ty)).copied()
    }

    pub fn is_ordering(&self, ty: TyId) -> bool {
        if let Some(base) = self.types.base_for(ty)
            && base.ordering.contains(&ty)
        {
            return true;
        }
        self.types.ordering.contains(&ty)
    }

    /// Logical owner of an internal storage address or a real thin Rust pointer.
    /// A Rust pointer to a DST is never reclassified as thin due to missing
    /// wide-pointer fields; that is incomplete producer metadata instead.
    pub fn thin_pointee(&self, ty: TyId) -> Option<TyId> {
        match self.shape(ty) {
            TypeShape::PlaceAddress { pointee } => Some(*pointee),
            TypeShape::Reference { pointee, .. } | TypeShape::RawPointer { pointee, .. }
                if !self.is_product(ty) && !self.requires_pointer_metadata(*pointee) =>
            {
                Some(*pointee)
            }
            _ => None,
        }
    }

    /// Number of logical fields without materializing an array-sized vector.
    pub fn field_count(&self, ty: TyId, variant: Option<u32>) -> Option<u64> {
        if let Some(variant) = variant {
            if !self.is_enum(ty) {
                return None;
            }
            return self
                .types
                .semantic_aggregate(ty)?
                .variants
                .get(variant as usize)
                .map(|fields| fields.len() as u64);
        }
        if self.is_enum(ty) {
            return None;
        }
        match self.shape(ty) {
            TypeShape::Unit => Some(0),
            TypeShape::Tuple(fields) => Some(fields.len() as u64),
            TypeShape::Array { length, .. } => Some(*length),
            _ => self
                .types
                .semantic_aggregate(ty)
                .map(|aggregate| aggregate.fields.len() as u64),
        }
    }

    /// A logical product, including arrays and wide pointer components.
    /// Enum variants require an explicit variant and are not products here.
    pub fn is_product(&self, ty: TyId) -> bool {
        !self.is_opaque_union(ty) && self.field_count(ty, None).is_some()
    }

    pub fn field_types(&self, ty: TyId, variant: Option<u32>) -> Option<Vec<TyId>> {
        if let Some(variant) = variant {
            if !self.is_enum(ty) {
                return None;
            }
            return self
                .types
                .semantic_aggregate(ty)?
                .variants
                .get(variant as usize)
                .cloned();
        }
        if self.is_enum(ty) {
            return None;
        }
        match self.shape(ty) {
            TypeShape::Unit => Some(Vec::new()),
            TypeShape::Tuple(fields) => Some(fields.clone()),
            TypeShape::Array { element, length } => {
                let length = usize::try_from(*length).ok()?;
                Some(vec![*element; length])
            }
            _ => self
                .types
                .semantic_aggregate(ty)
                .map(|aggregate| aggregate.fields.clone()),
        }
    }

    pub fn field_type(&self, ty: TyId, variant: Option<u32>, index: u32) -> Option<TyId> {
        if let Some(variant) = variant {
            if !self.is_enum(ty) {
                return None;
            }
            return self
                .types
                .semantic_aggregate(ty)?
                .variants
                .get(variant as usize)?
                .get(index as usize)
                .copied();
        }
        if self.is_enum(ty) {
            return None;
        }
        match self.shape(ty) {
            TypeShape::Tuple(fields) => fields.get(index as usize).copied(),
            TypeShape::Array { element, length } => {
                (u64::from(index) < *length).then_some(*element)
            }
            _ => self
                .types
                .semantic_aggregate(ty)?
                .fields
                .get(index as usize)
                .copied(),
        }
    }

    pub fn is_enum(&self, ty: TyId) -> bool {
        self.types.semantic_discriminants(ty).is_some()
    }

    pub fn variant_count(&self, ty: TyId) -> Option<usize> {
        if !self.is_enum(ty) {
            return None;
        }
        self.types
            .semantic_aggregate(ty)
            .map(|aggregate| aggregate.variants.len())
    }

    /// Variants the producer proved can be inhabited. `None` means unknown,
    /// as for a generic enum whose field types have not been instantiated.
    /// This is a semantic fact, independent of tag encoding and storage size.
    pub fn inhabited_variants(&self, ty: TyId) -> Option<&[u32]> {
        if let Some(base) = self.types.base_for(ty)
            && let Some(v) = base.semantic_inhabited_variants.get(&ty).map(Vec::as_slice)
        {
            return Some(v);
        }
        self.types
            .semantic_inhabited_variants
            .get(&ty)
            .map(Vec::as_slice)
    }

    /// Source-level discriminant bits, never the physical tag or niche value.
    /// Producers must register these even for niche and single-variant enums.
    pub fn discriminant(&self, ty: TyId, variant: u32) -> Option<u128> {
        self.types
            .semantic_discriminants(ty)?
            .get(variant as usize)
            .copied()
    }

    pub fn is_union(&self, ty: TyId) -> bool {
        self.types.is_union(ty)
    }

    /// Any union type (including `MaybeUninit<T>`), represented as an opaque
    /// raw-byte container in SoN and layout lowering.
    pub fn is_opaque_union(&self, ty: TyId) -> bool {
        self.is_union(ty) || self.maybe_uninit_inner(ty).is_some()
    }

    pub fn is_vector(&self, ty: TyId) -> bool {
        self.types.vector_layout(ty).is_some()
    }

    pub fn vector_layout(&self, ty: TyId) -> Option<VectorLayout> {
        self.types.vector_layout(ty)
    }
}

/// Physical SIMD lane representation, separate from nominal ADT fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VectorLayout {
    pub element: TyId,
    pub lanes: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TagEncoding {
    Empty,
    Single {
        variant: u32,
        discriminant: u128,
    },
    Direct {
        discriminants: Vec<u128>,
    },
    Niche {
        untagged_variant: u32,
        niche_variants: std::ops::RangeInclusive<u32>,
        niche_start: u128,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumLayout {
    pub tag: Option<FieldLayout>,
    pub encoding: TagEncoding,
}

pub trait TypeOracle {
    fn shape(&self, ty: TyId) -> &TypeShape;

    fn size_align(&self, ty: TyId) -> Option<SizeAlign>;

    /// Human-readable type, for dumps and diagnostics.
    fn describe(&self, ty: TyId) -> String;
}

/// A self-contained oracle: shapes plus the layout answers recorded by the
/// producer. Bodies built by the converter carry one of these.
/// Producer-certified borrow/ownership permission for a struct field (`rust-semantics.md` §B1).
///
/// Only emitted for non-union struct fields whose Rust type contract guarantees
/// immutability (`&T` with `T: Freeze`) or unique ownership (`&mut T` / `Box<T, Global>` with `T: Unpin`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FieldPerm {
    None,
    Frozen,
    Unique,
}

#[derive(Clone, Debug, Default)]
pub struct RecordedTypes {
    /// Optional read-only crate-wide base table (`TyId(0 .. base_len)`).
    /// Functions sharing the same `Arc<RecordedTypes>` base clone in O(1) and perform
    /// O(1) identity type mapping during inlining!
    base: Option<std::sync::Arc<RecordedTypes>>,
    base_len: u32,
    /// Private local type table (L47): all interning and lookups MUST go through
    /// the owning `RecordedTypes` methods so overlay IDs (`base_len + local`) can
    /// never collide with base table IDs (`0..base_len`).
    table: TypeTable,
    pub layouts: Vec<Option<SizeAlign>>,
    pub aggregates: HashMap<TyId, AggregateLayout>,
    /// ScalarPair lanes in physical ABI order, with their memory offsets.
    pub abi_pairs: HashMap<TyId, [FieldLayout; 2]>,
    pub enums: HashMap<TyId, EnumLayout>,
    /// Union fields overlap; copies preserve bytes without interpreting them.
    pub unions: HashSet<TyId>,
    pub vectors: HashMap<TyId, VectorLayout>,
    maybe_uninit: HashMap<TyId, TyId>,
    unsized_types: HashSet<TyId>,
    thin_unsized: HashSet<TyId>,
    static_slice_tails: HashMap<TyId, u32>,
    ordering: HashSet<TyId>,
    result_err: HashMap<TyId, u32>,
    semantic_aggregates: HashMap<TyId, SemanticAggregate>,
    semantic_discriminants: HashMap<TyId, Vec<u128>>,
    semantic_inhabited_variants: HashMap<TyId, Vec<u32>>,
    scalar_validity: HashMap<TyId, ScalarValidity>,
    /// Producer-certified `T: Freeze` (contains no `UnsafeCell` / interior mutability).
    freeze_types: HashSet<TyId>,
    /// Producer-certified `T: Unpin` (safe for `noalias` / `AliasDomain::Unique` on `&mut T` / `Box<T>`).
    unpin_types: HashSet<TyId>,
    /// Producer-certified `core::cell::UnsafeCell<T>` nominal types (forbids inner field-level Freeze).
    unsafe_cells: HashSet<TyId>,
    /// Producer-certified per-field `Freeze` bitmask for `!Freeze` structs/tuples (`bit i == 1` iff
    /// field `i` is `Freeze` and outer type is neither `UnsafeCell` nor `union`).
    field_freeze_masks: HashMap<TyId, u64>,
    /// Producer-certified struct field borrow permissions (`FieldPerm::Frozen` / `Unique`).
    field_permissions: HashMap<TyId, Vec<FieldPerm>>,
}

impl RecordedTypes {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a lightweight overlay view over a frozen crate-wide `Arc<RecordedTypes>`.
    pub fn with_base(base: std::sync::Arc<RecordedTypes>) -> Self {
        debug_assert!(base.base.is_none(), "nested RecordedTypes base is unsupported");
        let base_len = base.table.len() as u32;
        Self {
            base: Some(base),
            base_len,
            ..Self::default()
        }
    }

    #[inline]
    pub fn shares_base(&self, other: &Self) -> bool {
        match (&self.base, &other.base) {
            (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    #[inline]
    pub fn base_arc(&self) -> Option<&std::sync::Arc<RecordedTypes>> {
        self.base.as_ref()
    }

    /// Encode this `RecordedTypes` layer (excluding `self.base`, which is encoded once per crate).
    pub(crate) fn encode_layer(&self, w: &mut crate::codec::BinWriter) {
        use crate::codec::*;
        let shapes = self.table.shapes();
        w.write_usize(shapes.len());
        for shape in shapes {
            encode_type_shape(w, shape);
        }
        w.write_usize(self.layouts.len());
        for sa in &self.layouts {
            match sa {
                None => w.write_u8(0),
                Some(v) => {
                    w.write_u8(1);
                    encode_size_align(w, *v);
                }
            }
        }
        let mut aggs: Vec<_> = self.aggregates.iter().collect();
        aggs.sort_by_key(|(k, _)| k.0);
        w.write_usize(aggs.len());
        for (&k, v) in aggs {
            encode_ty_id(w, k);
            encode_aggregate_layout(w, v);
        }
        let mut pairs: Vec<_> = self.abi_pairs.iter().collect();
        pairs.sort_by_key(|(k, _)| k.0);
        w.write_usize(pairs.len());
        for (&k, v) in pairs {
            encode_ty_id(w, k);
            encode_field_layout(w, v[0]);
            encode_field_layout(w, v[1]);
        }
        let mut enums: Vec<_> = self.enums.iter().collect();
        enums.sort_by_key(|(k, _)| k.0);
        w.write_usize(enums.len());
        for (&k, v) in enums {
            encode_ty_id(w, k);
            encode_enum_layout(w, v);
        }
        let encode_ty_set = |w: &mut BinWriter, set: &HashSet<TyId>| {
            let mut items: Vec<TyId> = set.iter().copied().collect();
            items.sort_by_key(|t| t.0);
            w.write_usize(items.len());
            for t in items {
                encode_ty_id(w, t);
            }
        };
        encode_ty_set(w, &self.unions);
        let mut vecs: Vec<_> = self.vectors.iter().collect();
        vecs.sort_by_key(|(k, _)| k.0);
        w.write_usize(vecs.len());
        for (&k, &v) in vecs {
            encode_ty_id(w, k);
            encode_vector_layout(w, v);
        }
        let mut mu: Vec<_> = self.maybe_uninit.iter().collect();
        mu.sort_by_key(|(k, _)| k.0);
        w.write_usize(mu.len());
        for (&k, &v) in mu {
            encode_ty_id(w, k);
            encode_ty_id(w, v);
        }
        encode_ty_set(w, &self.unsized_types);
        encode_ty_set(w, &self.thin_unsized);
        let mut sst: Vec<_> = self.static_slice_tails.iter().collect();
        sst.sort_by_key(|(k, _)| k.0);
        w.write_usize(sst.len());
        for (&k, &v) in sst {
            encode_ty_id(w, k);
            w.write_u32(v);
        }
        encode_ty_set(w, &self.ordering);
        let mut re: Vec<_> = self.result_err.iter().collect();
        re.sort_by_key(|(k, _)| k.0);
        w.write_usize(re.len());
        for (&k, &v) in re {
            encode_ty_id(w, k);
            w.write_u32(v);
        }
        let mut sa: Vec<_> = self.semantic_aggregates.iter().collect();
        sa.sort_by_key(|(k, _)| k.0);
        w.write_usize(sa.len());
        for (&k, v) in sa {
            encode_ty_id(w, k);
            encode_semantic_aggregate(w, v);
        }
        let mut sd: Vec<_> = self.semantic_discriminants.iter().collect();
        sd.sort_by_key(|(k, _)| k.0);
        w.write_usize(sd.len());
        for (&k, v) in sd {
            encode_ty_id(w, k);
            w.write_usize(v.len());
            for &d in v {
                w.write_u128(d);
            }
        }
        let mut si: Vec<_> = self.semantic_inhabited_variants.iter().collect();
        si.sort_by_key(|(k, _)| k.0);
        w.write_usize(si.len());
        for (&k, v) in si {
            encode_ty_id(w, k);
            w.write_usize(v.len());
            for &iv in v {
                w.write_u32(iv);
            }
        }
        let mut sv: Vec<_> = self.scalar_validity.iter().collect();
        sv.sort_by_key(|(k, _)| k.0);
        w.write_usize(sv.len());
        for (&k, &v) in sv {
            encode_ty_id(w, k);
            encode_scalar_validity(w, v);
        }
        encode_ty_set(w, &self.freeze_types);
        encode_ty_set(w, &self.unpin_types);
        encode_ty_set(w, &self.unsafe_cells);
        let mut ffm: Vec<_> = self.field_freeze_masks.iter().collect();
        ffm.sort_by_key(|(k, _)| k.0);
        w.write_usize(ffm.len());
        for (&k, &v) in ffm {
            encode_ty_id(w, k);
            w.write_u64(v);
        }
        let mut fp: Vec<_> = self.field_permissions.iter().collect();
        fp.sort_by_key(|(k, _)| k.0);
        w.write_usize(fp.len());
        for (&k, v) in fp {
            encode_ty_id(w, k);
            w.write_usize(v.len());
            for &p in v {
                encode_field_perm(w, p);
            }
        }
    }

    pub(crate) fn decode_layer(
        r: &mut crate::codec::BinReader<'_>,
        base: Option<std::sync::Arc<RecordedTypes>>,
    ) -> Result<Self, String> {
        use crate::codec::*;
        let mut out = match base {
            Some(b) => Self::with_base(b),
            None => Self::new(),
        };
        let n_shapes = r.read_usize()?;
        for _ in 0..n_shapes {
            let shape = decode_type_shape(r)?;
            out.table.intern(shape);
        }
        let n_layouts = r.read_usize()?;
        out.layouts = Vec::with_capacity(n_layouts);
        for _ in 0..n_layouts {
            let v = match r.read_u8()? {
                0 => None,
                1 => Some(decode_size_align(r)?),
                t => return Err(format!("kfrc-ir codec: bad layout option {t}")),
            };
            out.layouts.push(v);
        }
        let n_aggs = r.read_usize()?;
        for _ in 0..n_aggs {
            let k = decode_ty_id(r)?;
            let v = decode_aggregate_layout(r)?;
            out.aggregates.insert(k, v);
        }
        let n_pairs = r.read_usize()?;
        for _ in 0..n_pairs {
            let k = decode_ty_id(r)?;
            let a = decode_field_layout(r)?;
            let b = decode_field_layout(r)?;
            out.abi_pairs.insert(k, [a, b]);
        }
        let n_enums = r.read_usize()?;
        for _ in 0..n_enums {
            let k = decode_ty_id(r)?;
            let v = decode_enum_layout(r)?;
            out.enums.insert(k, v);
        }
        let decode_ty_set = |r: &mut BinReader<'_>| -> Result<HashSet<TyId>, String> {
            let n = r.read_usize()?;
            let mut s = HashSet::with_capacity_and_hasher(n, Default::default());
            for _ in 0..n {
                s.insert(decode_ty_id(r)?);
            }
            Ok(s)
        };
        out.unions = decode_ty_set(r)?;
        let n_vecs = r.read_usize()?;
        for _ in 0..n_vecs {
            let k = decode_ty_id(r)?;
            let v = decode_vector_layout(r)?;
            out.vectors.insert(k, v);
        }
        let n_mu = r.read_usize()?;
        for _ in 0..n_mu {
            let k = decode_ty_id(r)?;
            let v = decode_ty_id(r)?;
            out.maybe_uninit.insert(k, v);
        }
        out.unsized_types = decode_ty_set(r)?;
        out.thin_unsized = decode_ty_set(r)?;
        let n_sst = r.read_usize()?;
        for _ in 0..n_sst {
            let k = decode_ty_id(r)?;
            let v = r.read_u32()?;
            out.static_slice_tails.insert(k, v);
        }
        out.ordering = decode_ty_set(r)?;
        let n_re = r.read_usize()?;
        for _ in 0..n_re {
            let k = decode_ty_id(r)?;
            let v = r.read_u32()?;
            out.result_err.insert(k, v);
        }
        let n_sa = r.read_usize()?;
        for _ in 0..n_sa {
            let k = decode_ty_id(r)?;
            let v = decode_semantic_aggregate(r)?;
            out.semantic_aggregates.insert(k, v);
        }
        let n_sd = r.read_usize()?;
        for _ in 0..n_sd {
            let k = decode_ty_id(r)?;
            let len = r.read_usize()?;
            let mut ds = Vec::with_capacity(len);
            for _ in 0..len {
                ds.push(r.read_u128()?);
            }
            out.semantic_discriminants.insert(k, ds);
        }
        let n_si = r.read_usize()?;
        for _ in 0..n_si {
            let k = decode_ty_id(r)?;
            let len = r.read_usize()?;
            let mut ivs = Vec::with_capacity(len);
            for _ in 0..len {
                ivs.push(r.read_u32()?);
            }
            out.semantic_inhabited_variants.insert(k, ivs);
        }
        let n_sv = r.read_usize()?;
        for _ in 0..n_sv {
            let k = decode_ty_id(r)?;
            let v = decode_scalar_validity(r)?;
            out.scalar_validity.insert(k, v);
        }
        out.freeze_types = decode_ty_set(r)?;
        out.unpin_types = decode_ty_set(r)?;
        out.unsafe_cells = decode_ty_set(r)?;
        let n_ffm = r.read_usize()?;
        for _ in 0..n_ffm {
            let k = decode_ty_id(r)?;
            let v = r.read_u64()?;
            out.field_freeze_masks.insert(k, v);
        }
        let n_fp = r.read_usize()?;
        for _ in 0..n_fp {
            let k = decode_ty_id(r)?;
            let len = r.read_usize()?;
            let mut perms = Vec::with_capacity(len);
            for _ in 0..len {
                perms.push(decode_field_perm(r)?);
            }
            out.field_permissions.insert(k, perms);
        }
        Ok(out)
    }

    #[inline]
    pub fn base_len(&self) -> u32 {
        self.base_len
    }

    #[inline]
    pub fn total_len(&self) -> usize {
        self.base_len as usize + self.table.len()
    }

    #[inline]
    pub fn overlay_len(&self) -> usize {
        self.table.len()
    }

    #[inline]
    fn base_for(&self, ty: TyId) -> Option<&RecordedTypes> {
        if ty.0 < self.base_len {
            self.base.as_deref()
        } else {
            None
        }
    }

    #[inline]
    pub fn shape(&self, ty: TyId) -> &TypeShape {
        if let Some(base) = self.base_for(ty) {
            return base.table.shape(ty);
        }
        self.table.shape(TyId(ty.0 - self.base_len))
    }

    #[inline]
    pub fn aggregate(&self, ty: TyId) -> Option<&AggregateLayout> {
        if let Some(base) = self.base_for(ty)
            && let Some(v) = base.aggregates.get(&ty)
        {
            return Some(v);
        }
        self.aggregates.get(&ty)
    }

    #[inline]
    pub fn abi_pair(&self, ty: TyId) -> Option<[FieldLayout; 2]> {
        if let Some(base) = self.base_for(ty)
            && let Some(v) = base.abi_pairs.get(&ty)
        {
            return Some(*v);
        }
        self.abi_pairs.get(&ty).copied()
    }

    #[inline]
    pub fn enum_layout(&self, ty: TyId) -> Option<&EnumLayout> {
        if let Some(base) = self.base_for(ty)
            && let Some(v) = base.enums.get(&ty)
        {
            return Some(v);
        }
        self.enums.get(&ty)
    }

    #[inline]
    pub fn is_union(&self, ty: TyId) -> bool {
        if let Some(base) = self.base_for(ty)
            && base.unions.contains(&ty)
        {
            return true;
        }
        self.unions.contains(&ty)
    }

    #[inline]
    pub fn vector_layout(&self, ty: TyId) -> Option<VectorLayout> {
        if let Some(base) = self.base_for(ty)
            && let Some(v) = base.vectors.get(&ty)
        {
            return Some(*v);
        }
        if let Some(v) = self.vectors.get(&ty).copied() {
            return Some(v);
        }
        if let TypeShape::Simd { element, lanes, .. } = self.shape(ty) {
            return Some(VectorLayout {
                element: *element,
                lanes: u32::from(*lanes),
            });
        }
        None
    }

    #[inline]
    pub fn intern_shape(&mut self, shape: TypeShape) -> TyId {
        if let Some(base) = &self.base
            && let Some(id) = base.table.lookup(&shape)
        {
            return id;
        }
        let local = self.table.intern(shape);
        TyId(self.base_len + local.0)
    }

    /// A producer-certified constraint, not proof that any particular node is
    /// initialized or valid. Union/MaybeUninit representations never inherit it.
    pub fn record_scalar_validity(&mut self, ty: TyId, validity: ScalarValidity) {
        assert!(!self.is_union(ty));
        self.scalar_validity.insert(ty, validity);
    }

    pub fn scalar_validity(&self, ty: TyId) -> Option<ScalarValidity> {
        if self.is_union(ty) {
            return None;
        }
        if let Some(base) = self.base_for(ty)
            && let Some(v) = base.scalar_validity.get(&ty).copied()
        {
            return Some(v);
        }
        self.scalar_validity.get(&ty).copied()
    }

    pub fn scalar_valid_range(&self, ty: TyId) -> Option<ScalarValidRange> {
        match self.scalar_validity(ty)? {
            ScalarValidity::Scalar(range) => Some(range),
            ScalarValidity::Pair { .. } => None,
        }
    }

    /// Mark the actual core MaybeUninit lang item after its inner type is known.
    /// Keep union identity and field layout; this does not make it a product.
    pub fn record_maybe_uninit(&mut self, wrapper: TyId, inner: TyId) {
        self.unions.insert(wrapper);
        self.maybe_uninit.insert(wrapper, inner);
    }

    pub fn record_unsized(&mut self, ty: TyId) {
        self.unsized_types.insert(ty);
    }

    pub fn record_thin_unsized(&mut self, ty: TyId) {
        self.record_unsized(ty);
        self.thin_unsized.insert(ty);
    }

    pub fn record_static_slice_tail(&mut self, ty: TyId, field: u32) {
        self.record_unsized(ty);
        self.static_slice_tails.insert(ty, field);
    }

    pub fn record_result_err(&mut self, ty: TyId, variant: u32) {
        self.result_err.insert(ty, variant);
    }

    pub fn record_ordering(&mut self, ty: TyId) {
        self.ordering.insert(ty);
    }

    pub fn record_freeze(&mut self, ty: TyId) {
        self.freeze_types.insert(ty);
    }

    #[inline]
    pub fn is_freeze(&self, ty: TyId) -> bool {
        if let Some(base) = self.base_for(ty)
            && base.freeze_types.contains(&ty)
        {
            return true;
        }
        self.freeze_types.contains(&ty)
    }

    pub fn record_unpin(&mut self, ty: TyId) {
        self.unpin_types.insert(ty);
    }

    pub fn record_unsafe_cell(&mut self, ty: TyId) {
        self.unsafe_cells.insert(ty);
    }

    #[inline]
    pub fn is_unsafe_cell(&self, ty: TyId) -> bool {
        if let Some(base) = self.base_for(ty)
            && base.unsafe_cells.contains(&ty)
        {
            return true;
        }
        self.unsafe_cells.contains(&ty)
    }

    pub fn record_field_freeze_mask(&mut self, ty: TyId, mask: u64) {
        if mask != 0 && !self.is_union(ty) && !self.is_unsafe_cell(ty) {
            self.field_freeze_masks.insert(ty, mask);
        }
    }

    #[inline]
    pub fn field_freeze_mask(&self, ty: TyId) -> u64 {
        if self.is_union(ty) || self.is_unsafe_cell(ty) {
            return 0;
        }
        if let Some(base) = self.base_for(ty)
            && let Some(&m) = base.field_freeze_masks.get(&ty)
        {
            return m;
        }
        self.field_freeze_masks.get(&ty).copied().unwrap_or(0)
    }

    #[inline]
    pub fn is_field_freeze(&self, ty: TyId, field_idx: usize) -> bool {
        if self.is_union(ty) || self.is_unsafe_cell(ty) {
            return false;
        }
        if self.is_freeze(ty) {
            return true;
        }
        field_idx < 64 && ((self.field_freeze_mask(ty) & (1u64 << field_idx)) != 0)
    }

    #[inline]
    pub fn is_unpin(&self, ty: TyId) -> bool {
        if let Some(base) = self.base_for(ty)
            && base.unpin_types.contains(&ty)
        {
            return true;
        }
        self.unpin_types.contains(&ty)
    }

    pub fn record_field_permissions(&mut self, ty: TyId, perms: Vec<FieldPerm>) {
        if !self.is_union(ty) && perms.iter().any(|&p| p != FieldPerm::None) {
            self.field_permissions.insert(ty, perms);
        }
    }

    #[inline]
    pub fn field_perm(&self, ty: TyId, field_idx: usize) -> FieldPerm {
        if self.is_union(ty) {
            return FieldPerm::None;
        }
        if let Some(base) = self.base_for(ty)
            && let Some(perms) = base.field_permissions.get(&ty)
        {
            return perms.get(field_idx).copied().unwrap_or(FieldPerm::None);
        }
        self.field_permissions
            .get(&ty)
            .and_then(|perms| perms.get(field_idx).copied())
            .unwrap_or(FieldPerm::None)
    }

    pub fn field_permissions(&self, ty: TyId) -> Option<&[FieldPerm]> {
        if self.is_union(ty) {
            return None;
        }
        if let Some(base) = self.base_for(ty)
            && let Some(perms) = base.field_permissions.get(&ty)
        {
            return Some(perms.as_slice());
        }
        self.field_permissions.get(&ty).map(Vec::as_slice)
    }

    pub fn record_vector(&mut self, ty: TyId, layout: VectorLayout) {
        self.vectors.insert(ty, layout);
    }

    pub fn record_abi_pair(&mut self, ty: TyId, fields: [FieldLayout; 2]) {
        self.abi_pairs.insert(ty, fields);
    }

    pub fn record_aggregate(&mut self, ty: TyId, layout: AggregateLayout) {
        // Bootstrap producers already carry logical fields alongside offsets.
        // Copy only those semantic facts; the view never receives the layout.
        self.record_semantic_aggregate(
            ty,
            SemanticAggregate {
                fields: layout.fields.iter().map(|field| field.ty).collect(),
                variants: layout
                    .variants
                    .iter()
                    .map(|fields| fields.iter().map(|field| field.ty).collect())
                    .collect(),
            },
        );
        self.aggregates.insert(ty, layout);
    }

    pub fn record_semantic_aggregate(&mut self, ty: TyId, aggregate: SemanticAggregate) {
        self.semantic_aggregates.insert(ty, aggregate);
    }

    pub fn record_semantic_enum(&mut self, ty: TyId, discriminants: Vec<u128>) {
        self.semantic_discriminants.insert(ty, discriminants);
    }

    pub fn record_semantic_inhabited_variants(&mut self, ty: TyId, variants: Vec<u32>) {
        self.semantic_inhabited_variants.insert(ty, variants);
    }

    pub fn semantic_aggregate(&self, ty: TyId) -> Option<&SemanticAggregate> {
        if let Some(base) = self.base_for(ty)
            && let Some(v) = base.semantic_aggregates.get(&ty)
        {
            return Some(v);
        }
        self.semantic_aggregates.get(&ty)
    }

    pub fn semantic_discriminants(&self, ty: TyId) -> Option<&[u128]> {
        if let Some(base) = self.base_for(ty)
            && let Some(v) = base.semantic_discriminants.get(&ty).map(Vec::as_slice)
        {
            return Some(v);
        }
        self.semantic_discriminants.get(&ty).map(Vec::as_slice)
    }

    pub fn semantic(&self) -> SemanticTypes<'_> {
        SemanticTypes { types: self }
    }

    pub fn record_union(&mut self, ty: TyId, fields: Vec<FieldLayout>) {
        self.record_aggregate(
            ty,
            AggregateLayout {
                fields,
                variants: Vec::new(),
            },
        );
        self.unions.insert(ty);
    }

    pub fn field(&self, ty: TyId, variant: Option<u32>, index: u32) -> Option<FieldLayout> {
        let layout = self.aggregate(ty)?;
        let fields = match variant {
            Some(variant) => layout.variants.get(variant as usize)?,
            None => &layout.fields,
        };
        fields.get(index as usize).copied()
    }

    // Layouts for synthetic types on the x86-64 target. Keep front-end supplied
    // layouts, unsized pointees and layout-free shapes on their explicit paths.
    fn intern_scalar(&mut self, shape: TypeShape, size: u64) -> TyId {
        self.intern(shape, Some(SizeAlign { size, align: size }))
    }

    pub fn intern_int(&mut self, width: IntegerWidth, signed: bool) -> TyId {
        self.intern_scalar(TypeShape::Int { width, signed }, u64::from(width.bits(64)) / 8)
    }

    pub fn intern_float(&mut self, bits: u8) -> TyId {
        assert!(matches!(bits, 32 | 64));
        self.intern_scalar(TypeShape::Float { bits }, u64::from(bits) / 8)
    }

    pub fn intern_bool(&mut self) -> TyId {
        self.intern_scalar(TypeShape::Bool, 1)
    }

    pub fn intern_unit(&mut self) -> TyId {
        self.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }))
    }

    pub fn intern_thin_ptr(&mut self, pointee: TyId, mutability: Mutability) -> TyId {
        self.intern_scalar(TypeShape::RawPointer { pointee, mutability }, 8)
    }

    pub fn intern_thin_ref(&mut self, pointee: TyId, mutability: Mutability) -> TyId {
        self.intern_scalar(TypeShape::Reference { pointee, mutability }, 8)
    }

    pub fn intern_adt(&mut self, name: &str, size: u64, align: u64) -> TyId {
        self.intern(TypeShape::Adt { name: name.into() }, Some(SizeAlign { size, align }))
    }

    pub fn intern(&mut self, shape: TypeShape, layout: Option<SizeAlign>) -> TyId {
        if let Some(base) = &self.base
            && let Some(id) = base.table.lookup(&shape)
        {
            return id;
        }
        let layout = layout.or_else(|| {
            matches!(shape, TypeShape::PlaceAddress { .. })
                .then_some(SizeAlign { size: 8, align: 8 })
        });
        let local = self.table.intern(shape);
        let index = local.0 as usize;
        if self.layouts.len() <= index {
            self.layouts.resize(index + 1, None);
        }
        if self.layouts[index].is_none() {
            self.layouts[index] = layout;
        }
        TyId(self.base_len + local.0)
    }
    /// Guaranteed dereferenceable byte count for a thin safe Rust reference (`&T` / `&mut T`).
    /// Returns `0` for raw pointers, fat references (`&[T]`, `&str`, `&dyn Trait`), or non-references.
    #[inline]
    pub fn ref_deref_bytes(&self, ty: TyId) -> u32 {
        if let TypeShape::Reference { pointee, .. } = self.shape(ty)
            && self.size_align(ty).is_some_and(|sa| sa.size == 8)
            && let Some(sa) = self.size_align(*pointee)
        {
            u32::try_from(sa.size).unwrap_or(u32::MAX)
        } else {
            0
        }
    }

    /// Guaranteed alignment for safe Rust references `&T` / `&mut T` (and `&[T]` element alignment).
    /// Returns `1` for raw pointers (`*const T` / `*mut T`) or non-references.
    #[inline]
    pub fn guaranteed_ref_align(&self, ty: TyId) -> u64 {
        let TypeShape::Reference { pointee, .. } = self.shape(ty) else {
            return 1;
        };
        let align = match self.shape(*pointee) {
            TypeShape::Slice { element } => self.size_align(*element).map_or(1, |sa| sa.align),
            TypeShape::Str => 1,
            _ => self.size_align(*pointee).map_or(1, |sa| sa.align),
        };
        if align >= 2 && align.is_power_of_two() {
            align
        } else {
            1
        }
    }

    /// True if `ty` is a thin (`<= 8` byte) Rust type statically guaranteed non-null
    /// (`&T`, `&mut T`, `NonNull<T>`, `Box<T>`, `NonZero*`).
    #[inline]
    pub fn is_thin_non_null(&self, ty: TyId) -> bool {
        if !self.size_align(ty).is_some_and(|sa| sa.size <= 8) {
            return false;
        }
        match self.shape(ty) {
            TypeShape::Reference { .. } => true,
            TypeShape::Adt { name } => {
                name.starts_with("core::ptr::non_null::NonNull<")
                    || name.starts_with("alloc::boxed::Box<")
                    || name.starts_with("core::num::nonzero::NonZero<")
                    || name.starts_with("core::num::NonZero")
            }
            _ => false,
        }
    }

    /// True if `ty` is statically proven `Freeze` (no interior mutability) or a pure primitive
    /// scalar/pointer/reference/array/slice thereof, strictly excluding `UnsafeCell` and `union`.
    pub fn is_freeze_or_primitive(&self, ty: TyId) -> bool {
        if self.is_unsafe_cell(ty) || self.is_union(ty) {
            return false;
        }
        if self.is_freeze(ty) {
            return true;
        }
        match self.shape(ty) {
            TypeShape::Unit
            | TypeShape::Never
            | TypeShape::Bool
            | TypeShape::Char
            | TypeShape::Int { .. }
            | TypeShape::Float { .. }
            | TypeShape::RawPointer { .. }
            | TypeShape::Reference { .. }
            | TypeShape::Str => true,
            TypeShape::Array { element, .. } | TypeShape::Slice { element } => {
                self.is_freeze_or_primitive(*element)
            }
            _ => false,
        }
    }

    /// Authoritative cross-owner type import (L14 + L47):
    /// - Reuses `ty` verbatim ONLY when `self` and `src` share the exact same `Arc<RecordedTypes>`
    ///   base AND `ty.0 < self.base_len` (common base prefix).
    /// - Otherwise recursively remaps all child `TyId`s (including `TypeShape::Simd.element`) and
    ///   migrates ALL side-table metadata (`aggregates`, `abi_pairs`, `enums`, `unions`, `vectors`,
    ///   `maybe_uninit`, `unsized_types`, `thin_unsized`, `static_slice_tails`, `ordering`,
    ///   `semantic_aggregates`, `semantic_discriminants`, `semantic_inhabited_variants`,
    ///   `scalar_validity`).
    pub fn import_ty(
        &mut self,
        src: &RecordedTypes,
        ty: TyId,
        cache: &mut HashMap<TyId, TyId>,
    ) -> TyId {
        if let Some(&mapped) = cache.get(&ty) {
            return mapped;
        }
        let shared_base_id = self.shares_base(src) && ty.0 < self.base_len;
        let dst_ty = if shared_base_id {
            ty
        } else {
            let new_shape = match src.shape(ty).clone() {
                TypeShape::Tuple(elems) => {
                    let mapped = elems
                        .into_iter()
                        .map(|e| self.import_ty(src, e, cache))
                        .collect();
                    TypeShape::Tuple(mapped)
                }
                TypeShape::Array { element, length } => TypeShape::Array {
                    element: self.import_ty(src, element, cache),
                    length,
                },
                TypeShape::Slice { element } => TypeShape::Slice {
                    element: self.import_ty(src, element, cache),
                },
                TypeShape::Reference {
                    mutability,
                    pointee,
                } => TypeShape::Reference {
                    mutability,
                    pointee: self.import_ty(src, pointee, cache),
                },
                TypeShape::RawPointer {
                    mutability,
                    pointee,
                } => TypeShape::RawPointer {
                    mutability,
                    pointee: self.import_ty(src, pointee, cache),
                },
                TypeShape::PlaceAddress { pointee } => TypeShape::PlaceAddress {
                    pointee: self.import_ty(src, pointee, cache),
                },
                TypeShape::Simd {
                    element,
                    lanes,
                    nominal,
                } => TypeShape::Simd {
                    element: self.import_ty(src, element, cache),
                    lanes,
                    nominal,
                },
                other => other,
            };
            let sa = src.size_align(ty);
            self.intern(new_shape, sa)
        };
        cache.insert(ty, dst_ty);

        // If this `ty` lives purely in the shared read-only base and `src` added no overlay
        // side-table overrides for it, we're done in O(1)!
        if shared_base_id
            && !src.aggregates.contains_key(&ty)
            && !src.abi_pairs.contains_key(&ty)
            && !src.enums.contains_key(&ty)
            && !src.unions.contains(&ty)
            && !src.vectors.contains_key(&ty)
            && !src.maybe_uninit.contains_key(&ty)
            && !src.unsized_types.contains(&ty)
            && !src.thin_unsized.contains(&ty)
            && !src.static_slice_tails.contains_key(&ty)
            && !src.ordering.contains(&ty)
            && !src.result_err.contains_key(&ty)
            && !src.semantic_aggregates.contains_key(&ty)
            && !src.semantic_discriminants.contains_key(&ty)
            && !src.semantic_inhabited_variants.contains_key(&ty)
            && !src.scalar_validity.contains_key(&ty)
            && !src.freeze_types.contains(&ty)
            && !src.unpin_types.contains(&ty)
            && !src.unsafe_cells.contains(&ty)
            && !src.field_freeze_masks.contains_key(&ty)
            && !src.field_permissions.contains_key(&ty)
        {
            return dst_ty;
        }

        // Migrate union & MaybeUninit identity FIRST (before scalar_validity assert!).
        if src.is_union(ty) && !self.is_union(dst_ty) {
            self.unions.insert(dst_ty);
        }
        if let Some(inner) = src.semantic().maybe_uninit_inner(ty)
            && self.semantic().maybe_uninit_inner(dst_ty).is_none()
        {
            let m_inner = self.import_ty(src, inner, cache);
            self.record_maybe_uninit(dst_ty, m_inner);
        }
        if src.semantic().is_unsized(ty) && !self.semantic().is_unsized(dst_ty) {
            self.record_unsized(dst_ty);
        }
        if src.semantic().is_thin_unsized(ty) && !self.semantic().is_thin_unsized(dst_ty) {
            self.record_thin_unsized(dst_ty);
        }
        if let Some(tail) = src.semantic().static_slice_tail(ty)
            && self.semantic().static_slice_tail(dst_ty).is_none()
        {
            self.record_static_slice_tail(dst_ty, tail);
        }
        if let Some(err) = src.semantic().result_err(ty) {
            self.record_result_err(dst_ty, err);
        }
        if src.semantic().is_ordering(ty) && !self.semantic().is_ordering(dst_ty) {
            self.record_ordering(dst_ty);
        }
        if src.is_freeze(ty) && !self.is_freeze(dst_ty) {
            self.record_freeze(dst_ty);
        }
        if src.is_unpin(ty) && !self.is_unpin(dst_ty) {
            self.record_unpin(dst_ty);
        }
        if src.is_unsafe_cell(ty) && !self.is_unsafe_cell(dst_ty) {
            self.record_unsafe_cell(dst_ty);
        }
        let ffm = src.field_freeze_mask(ty);
        if ffm != 0 && self.field_freeze_mask(dst_ty) == 0 {
            self.record_field_freeze_mask(dst_ty, ffm);
        }
        if let Some(perms) = src.field_permissions(ty)
            && self.field_permissions(dst_ty).is_none()
        {
            self.record_field_permissions(dst_ty, perms.to_vec());
        }
        if let Some(vec_l) = src.vector_layout(ty)
            && self.vector_layout(dst_ty).is_none()
        {
            let m_elem = self.import_ty(src, vec_l.element, cache);
            self.record_vector(
                dst_ty,
                VectorLayout {
                    element: m_elem,
                    lanes: vec_l.lanes,
                },
            );
        }
        if let Some(agg) = src.aggregate(ty).cloned()
            && self.aggregate(dst_ty).is_none()
        {
            let fields = agg
                .fields
                .into_iter()
                .map(|fl| FieldLayout {
                    ty: self.import_ty(src, fl.ty, cache),
                    offset: fl.offset,
                })
                .collect();
            let variants = agg
                .variants
                .into_iter()
                .map(|v| {
                    v.into_iter()
                        .map(|fl| FieldLayout {
                            ty: self.import_ty(src, fl.ty, cache),
                            offset: fl.offset,
                        })
                        .collect()
                })
                .collect();
            self.record_aggregate(dst_ty, AggregateLayout { fields, variants });
        } else if let Some(sagg) = src.semantic_aggregate(ty).cloned()
            && self.semantic_aggregate(dst_ty).is_none()
        {
            let fields = sagg
                .fields
                .into_iter()
                .map(|ft| self.import_ty(src, ft, cache))
                .collect();
            let variants = sagg
                .variants
                .into_iter()
                .map(|v| {
                    v.into_iter()
                        .map(|ft| self.import_ty(src, ft, cache))
                        .collect()
                })
                .collect();
            self.record_semantic_aggregate(dst_ty, SemanticAggregate { fields, variants });
        }
        if let Some(pair) = src.abi_pair(ty)
            && self.abi_pair(dst_ty).is_none()
        {
            let p0 = FieldLayout {
                ty: self.import_ty(src, pair[0].ty, cache),
                offset: pair[0].offset,
            };
            let p1 = FieldLayout {
                ty: self.import_ty(src, pair[1].ty, cache),
                offset: pair[1].offset,
            };
            self.record_abi_pair(dst_ty, [p0, p1]);
        }
        if let Some(el) = src.enum_layout(ty).cloned()
            && self.enum_layout(dst_ty).is_none()
        {
            let tag = el.tag.map(|t| FieldLayout {
                ty: self.import_ty(src, t.ty, cache),
                offset: t.offset,
            });
            self.enums.insert(
                dst_ty,
                EnumLayout {
                    tag,
                    encoding: el.encoding,
                },
            );
        }
        if let Some(discs) = src.semantic_discriminants(ty).map(|d| d.to_vec())
            && self.semantic_discriminants(dst_ty).is_none()
        {
            self.record_semantic_enum(dst_ty, discs);
        }
        if let Some(inhab) = src.semantic().inhabited_variants(ty).map(|v| v.to_vec())
            && self.semantic().inhabited_variants(dst_ty).is_none()
        {
            self.record_semantic_inhabited_variants(dst_ty, inhab);
        }
        if let Some(sv) = src.scalar_validity(ty)
            && self.scalar_validity(dst_ty).is_none()
            && !self.is_union(dst_ty)
        {
            self.record_scalar_validity(dst_ty, sv);
        }
        dst_ty
    }
}

impl TypeOracle for RecordedTypes {
    #[inline]
    fn shape(&self, ty: TyId) -> &TypeShape {
        if let Some(base) = self.base_for(ty) {
            return base.table.shape(ty);
        }
        self.table.shape(TyId(ty.0 - self.base_len))
    }

    fn size_align(&self, ty: TyId) -> Option<SizeAlign> {
        if let Some(base) = self.base_for(ty) {
            return base.size_align(ty);
        }
        let local_idx = (ty.0 - self.base_len) as usize;
        if let Some(sa) = self.layouts.get(local_idx).copied().flatten() {
            return Some(sa);
        }
        // Fallback for primitive shapes interned directly into `self.table` without explicit
        // `layouts` entry so narrow primitives (e.g. `bool`, `u8`, `u16`, `u32`) NEVER silently
        // default to 8 bytes in downstream codegen!
        match self.shape(ty) {
            TypeShape::Unit | TypeShape::Never => Some(SizeAlign { size: 0, align: 1 }),
            TypeShape::Bool => Some(SizeAlign { size: 1, align: 1 }),
            TypeShape::Char => Some(SizeAlign { size: 4, align: 4 }),
            TypeShape::Int { width, .. } => {
                let bytes = u64::from(width.bits(64) / 8);
                Some(SizeAlign {
                    size: bytes,
                    align: bytes,
                })
            }
            TypeShape::Float { bits } => {
                let bytes = u64::from(*bits / 8);
                Some(SizeAlign {
                    size: bytes,
                    align: bytes,
                })
            }
            TypeShape::Simd { element, lanes, .. } => {
                let elem_sa = self.size_align(*element)?;
                let total = elem_sa.size.checked_mul(u64::from(*lanes))?;
                let align = total.next_power_of_two().clamp(1, 64);
                Some(SizeAlign { size: total, align })
            }
            TypeShape::PlaceAddress { .. } => Some(SizeAlign { size: 8, align: 8 }),
            _ => None,
        }
    }

    fn describe(&self, ty: TyId) -> String {
        if let Some(base) = self.base_for(ty) {
            return base.describe(ty);
        }
        match self.shape(ty) {
            TypeShape::Simd {
                element,
                lanes,
                nominal,
            } => {
                if let Some(name) = nominal {
                    name.clone()
                } else {
                    format!("simd<{}x{lanes}>", self.describe(*element))
                }
            }
            TypeShape::PlaceAddress { pointee } => format!("addr({})", self.describe(*pointee)),
            TypeShape::Reference {
                mutability,
                pointee,
            } => {
                let m = if *mutability == crate::Mutability::Mut {
                    "mut "
                } else {
                    ""
                };
                format!("&{m}{}", self.describe(*pointee))
            }
            TypeShape::RawPointer {
                mutability,
                pointee,
            } => {
                let m = if *mutability == crate::Mutability::Mut {
                    "mut"
                } else {
                    "const"
                };
                format!("*{m} {}", self.describe(*pointee))
            }
            TypeShape::Slice { element } => format!("[{}]", self.describe(*element)),
            TypeShape::Array { element, length } => format!("[{}; {length}]", self.describe(*element)),
            TypeShape::Tuple(elems) => {
                let parts: Vec<String> = elems.iter().map(|&e| self.describe(e)).collect();
                if parts.len() == 1 {
                    format!("({},)", parts[0])
                } else {
                    format!("({})", parts.join(", "))
                }
            }
            _ => self.table.display(TyId(ty.0 - self.base_len)).to_string(),
        }
    }
}

#[cfg(test)]
mod semantic_tests {
    use super::*;
    use crate::IntegerWidth;

    #[test]
    fn single_variant_layout_does_not_make_a_struct_an_enum() {
        let mut types = RecordedTypes::new();
        let byte = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W8,
                signed: false,
            },
            None,
        );
        let structure = types.intern(
            TypeShape::Adt {
                name: "Record".into(),
            },
            None,
        );
        let empty = types.intern(
            TypeShape::Adt {
                name: "Empty".into(),
            },
            None,
        );
        let field = FieldLayout {
            ty: byte,
            offset: 7,
        };
        types.record_aggregate(
            structure,
            AggregateLayout {
                fields: vec![field],
                variants: vec![vec![field]],
            },
        );
        types.record_aggregate(
            empty,
            AggregateLayout {
                fields: Vec::new(),
                variants: vec![Vec::new()],
            },
        );
        let semantic = types.semantic();
        assert!(!semantic.is_enum(structure));
        assert!(!semantic.is_enum(empty));
        assert_eq!(semantic.field_types(structure, None), Some(vec![byte]));
        assert_eq!(semantic.field_types(empty, None), Some(Vec::new()));
        assert_eq!(semantic.variant_count(structure), None);
        assert_eq!(semantic.field_type(structure, Some(0), 0), None);
    }

    #[test]
    fn semantic_fields_exist_without_any_layout() {
        let mut types = RecordedTypes::new();
        let byte = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W8,
                signed: false,
            },
            None,
        );
        let structure = types.intern(
            TypeShape::Adt {
                name: "Unlaid".into(),
            },
            None,
        );
        types.record_semantic_aggregate(
            structure,
            SemanticAggregate {
                fields: vec![byte],
                variants: Vec::new(),
            },
        );
        assert!(types.aggregates.is_empty());
        assert_eq!(types.size_align(structure), None);
        assert_eq!(types.semantic().field_type(structure, None, 0), Some(byte));
    }

    #[test]
    fn logical_discriminants_are_independent_of_niche_encoding() {
        let mut types = RecordedTypes::new();
        let ty = types.intern(
            TypeShape::Adt {
                name: "Choice".into(),
            },
            None,
        );
        types.record_semantic_aggregate(
            ty,
            SemanticAggregate {
                fields: Vec::new(),
                variants: vec![Vec::new(), Vec::new()],
            },
        );
        types.enums.insert(
            ty,
            EnumLayout {
                tag: None,
                encoding: TagEncoding::Niche {
                    untagged_variant: 1,
                    niche_variants: 0..=0,
                    niche_start: 0,
                },
            },
        );
        assert!(!types.semantic().is_enum(ty));
        assert_eq!(types.semantic().discriminant(ty, 0), None);
        types.record_semantic_enum(ty, vec![11, 29]);
        assert!(types.semantic().is_enum(ty));
        assert_eq!(types.semantic().variant_count(ty), Some(2));
        assert_eq!(types.semantic().discriminant(ty, 0), Some(11));
        assert_eq!(types.semantic().discriminant(ty, 1), Some(29));
        assert_eq!(types.semantic().field_types(ty, Some(1)), Some(Vec::new()));
        assert_eq!(types.semantic().field_types(ty, None), None);
        assert_eq!(types.semantic().discriminant(ty, 2), None);
    }
}
