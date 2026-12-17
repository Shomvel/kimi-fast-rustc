//! Types as the SoN sees them: interned `TyId`s with a structural shape.

use crate::fx_hash::HashMap;
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TyId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntegerWidth {
    W8,
    W16,
    W32,
    W64,
    W128,
    /// `isize`/`usize`: pointer width (64 on the only PoC target).
    Pointer,
}

impl IntegerWidth {
    pub fn bits(self, pointer_bits: u8) -> u8 {
        match self {
            Self::W8 => 8,
            Self::W16 => 16,
            Self::W32 => 32,
            Self::W64 => 64,
            Self::W128 => 128,
            Self::Pointer => pointer_bits,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mutability {
    Not,
    Mut,
}

/// kfrc's own structural view of a type. Variants beyond the scalar ones are
/// representable now so that unsupported input is rejected by kind, not lost.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TypeShape {
    /// Definition-level type parameter; no layout is available until R→S.
    Param {
        index: u32,
        name: String,
    },
    Bool,
    Char,
    Int {
        width: IntegerWidth,
        signed: bool,
    },
    Float {
        bits: u8,
    },
    /// First-class SSA SIMD vector type (`128 / 256 / 512`-bit).
    /// - Synthetic internal SIMD (e.g., `autovec` / `slp`) uses `nominal: None`.
    /// - Rust `#[repr(simd)]` ADTs (`__m128i`, `__m256i`, `__m512i`, user `#[repr(simd)]`)
    ///   carry `nominal: Some(name)` so distinct nominal types never collide in `TypeTable`!
    Simd {
        element: TyId,
        lanes: u16,
        nominal: Option<String>,
    },
    /// `()` and other zero-element tuples.
    Unit,
    Never,
    Tuple(Vec<TyId>),
    Array {
        element: TyId,
        length: u64,
    },
    Slice {
        element: TyId,
    },
    Str,
    Reference {
        mutability: Mutability,
        pointee: TyId,
    },
    RawPointer {
        mutability: Mutability,
        pointee: TyId,
    },
    /// IR storage address with a thin representation, including for DST places.
    /// Metadata belongs to the enclosing place, not to this address value.
    /// This is not a Rust raw pointer or reference type.
    PlaceAddress {
        pointee: TyId,
    },
    /// A struct, enum or union, by producer identity. Rustc producers include
    /// a stable fingerprint in this diagnostic label; names alone prove no
    /// built-in semantics. Logical fields are recorded separately.
    Adt {
        name: String,
    },
    /// A function item type: zero-sized, names one function.
    FunctionItem {
        name: String,
    },
    /// Anything the PoC does not model yet, by display name.
    Other {
        name: String,
    },
}

impl TypeShape {
    pub const fn is_float(&self) -> bool {
        matches!(self, Self::Float { .. })
    }

    pub const fn is_int128(&self) -> bool {
        matches!(self, Self::Int { width: IntegerWidth::W128, .. })
    }

    pub const fn is_unsigned_int(&self) -> bool {
        matches!(self, Self::Int { signed: false, .. })
    }

    pub const fn is_shared_ref(&self) -> bool {
        matches!(self, Self::Reference { mutability: Mutability::Not, .. })
    }

    pub const fn is_rust_pointer(&self) -> bool {
        matches!(self, Self::Reference { .. } | Self::RawPointer { .. })
    }

    /// Include internal addresses even when the pointee is unsized.
    pub const fn is_address(&self) -> bool {
        self.is_rust_pointer() || matches!(self, Self::PlaceAddress { .. })
    }
}

/// An append-only interner from shapes to `TyId`s.
#[derive(Clone, Debug, Default)]
pub struct TypeTable {
    shapes: Vec<TypeShape>,
    index: HashMap<TypeShape, TyId>,
}

impl TypeTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lookup(&self, shape: &TypeShape) -> Option<TyId> {
        self.index.get(shape).copied()
    }

    pub fn intern(&mut self, shape: TypeShape) -> TyId {
        if let Some(id) = self.index.get(&shape) {
            return *id;
        }
        let id = TyId(self.shapes.len() as u32);
        self.shapes.push(shape.clone());
        self.index.insert(shape, id);
        id
    }

    pub fn shape(&self, ty: TyId) -> &TypeShape {
        &self.shapes[ty.0 as usize]
    }

    pub fn shapes(&self) -> &[TypeShape] {
        &self.shapes
    }

    pub fn len(&self) -> usize {
        self.shapes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.shapes.is_empty()
    }

    pub fn display(&self, ty: TyId) -> TypeDisplay<'_> {
        TypeDisplay { table: self, ty }
    }
}

pub struct TypeDisplay<'a> {
    table: &'a TypeTable,
    ty: TyId,
}

impl fmt::Display for TypeDisplay<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.table.shape(self.ty) {
            TypeShape::Param { name, .. } => formatter.write_str(name),
            TypeShape::Bool => formatter.write_str("bool"),
            TypeShape::Char => formatter.write_str("char"),
            TypeShape::Int { width, signed } => {
                let prefix = if *signed { "i" } else { "u" };
                match width {
                    IntegerWidth::Pointer => write!(formatter, "{prefix}size"),
                    other => write!(formatter, "{prefix}{}", other.bits(64)),
                }
            }
            TypeShape::Float { bits } => write!(formatter, "f{bits}"),
            TypeShape::Simd {
                element,
                lanes,
                nominal,
            } => {
                if let Some(name) = nominal {
                    write!(formatter, "{name}")
                } else {
                    write!(formatter, "simd<{}x{lanes}>", self.table.display(*element))
                }
            }
            TypeShape::Unit => formatter.write_str("()"),
            TypeShape::Never => formatter.write_str("!"),
            TypeShape::Tuple(elements) => {
                formatter.write_str("(")?;
                for (index, element) in elements.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{}", self.table.display(*element))?;
                }
                if elements.len() == 1 {
                    formatter.write_str(",")?;
                }
                formatter.write_str(")")
            }
            TypeShape::Array { element, length } => {
                write!(formatter, "[{}; {length}]", self.table.display(*element))
            }
            TypeShape::Slice { element } => write!(formatter, "[{}]", self.table.display(*element)),
            TypeShape::Str => formatter.write_str("str"),
            TypeShape::Reference {
                mutability,
                pointee,
            } => {
                let mutability = if *mutability == Mutability::Mut {
                    "mut "
                } else {
                    ""
                };
                write!(formatter, "&{mutability}{}", self.table.display(*pointee))
            }
            TypeShape::RawPointer {
                mutability,
                pointee,
            } => {
                let mutability = if *mutability == Mutability::Mut {
                    "mut"
                } else {
                    "const"
                };
                write!(formatter, "*{mutability} {}", self.table.display(*pointee))
            }
            TypeShape::PlaceAddress { pointee } => {
                write!(formatter, "addr({})", self.table.display(*pointee))
            }
            TypeShape::Adt { name }
            | TypeShape::FunctionItem { name }
            | TypeShape::Other { name } => formatter.write_str(name),
        }
    }
}

/// High-level semantic category for `Opcode::HeapAlloc` (Backend v3 M4 / `mir-heap-pea.md` §2.1).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HeapAllocKind {
    /// Fixed-size single-object allocation (`Box::new` / `LangItem::ExchangeMalloc`).
    BoxedObject = 0,
    /// Growable container backing buffer (`RawVec` / `Vec` / `String`).
    GrowableBuf = 1,
    /// Generic raw byte allocation (`__rust_alloc` / `__rust_alloc_zeroed`).
    #[default]
    RawBytes = 2,
}

/// Side-table metadata for one `Opcode::HeapAlloc` site stored in `Function::heap_allocs`,
/// replacing the legacy `rec.aux == 1` zeroed magic number while preserving 16B `InstRec`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HeapAllocDecl {
    pub kind: HeapAllocKind,
    /// Known pointee / element type (`T` for `Box<T>` or `RawVec<T>`), or `None` if erased.
    pub elem_ty: Option<TyId>,
    /// Whether the allocator must zero-initialize the memory (`__rust_alloc_zeroed`).
    pub zeroed: bool,
    /// Whether elements require running `Drop` (gates Loop-Carried Perceus soundness S3).
    pub elem_needs_drop: bool,
    /// Whether this site satisfies Rust's standard elidable allocator contract (`allockind("alloc")`).
    pub elidable_std_alloc: bool,
    /// Original allocator symbol index in `Function::symbols` (for v0-mangled Rust 1.94+ shims
    /// such as `_RNvCs...7___rustc12___rust_alloc`), or `None` for bare `__rust_alloc[_zeroed]`.
    pub alloc_sym: Option<u32>,
}

impl HeapAllocDecl {
    /// Conservative legacy declaration for `rec.aux == 0` (non-zeroed) or `1` (zeroed).
    #[inline]
    pub const fn legacy(zeroed: bool) -> Self {
        Self {
            kind: HeapAllocKind::RawBytes,
            elem_ty: None,
            zeroed,
            elem_needs_drop: false,
            elidable_std_alloc: true,
            alloc_sym: None,
        }
    }
}

/// Pillar 5 (`SemanticOpsStore`) high-level structured slice/loop pattern hint
/// (`backend-core-upgrades.md` §2.1, Backend v3 M5).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SemanticLoopKind {
    CountedSlice = 0,
    ChunksExact = 1,
    Windows = 2,
    SliceIter = 3,
    SliceCopyFromSlice = 4,
    SliceEqCmp = 5,
}

/// Compact frontend hint attached to `Function::semantic_loops` so Tier 2 SCEV & VPlan
/// can recognize structured slice loops directly without heavy pattern rediscovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SemanticLoopHint {
    pub kind: SemanticLoopKind,
    pub header_bb: u32,
    pub step_bytes: u32,
}
