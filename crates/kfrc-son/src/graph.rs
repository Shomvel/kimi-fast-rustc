//! Function graph storage (`docs/design/ir/graph.md`).
//!
//! Nodes are 16-byte records in creation order with two side columns
//! (control input and result type). Nodes with more than two inputs keep them
//! in a shared pool. There are no use lists: a replaced node forwards to its
//! replacement, and `compact` rewrites inputs through the forwarding table
//! and drops dead nodes, preserving creation order.

use std::fmt::{self, Write as _};

use kfrc_body::{RecordedTypes, TyId, TypeOracle};

#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u32);

impl NodeId {
    pub const NONE: Self = Self(u32::MAX);

    pub fn index(self) -> usize {
        self.0 as usize
    }

    pub fn is_none(self) -> bool {
        self == Self::NONE
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "n{}", self.0)
    }
}

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Opcode {
    /// Produces `(Control, Effect, parameters…)`; read through projections.
    Start,
    /// `payload` selects a result of a multi-result node.
    Projection,
    /// Control merge; inputs are the predecessor `Jump`s, in order.
    Region,
    /// One control edge into a `Region`.
    Jump,
    /// Two-way branch on a `bool`; projection 0 is true, 1 is false.
    If,
    /// L-only integer dispatch; payload indexes raw-bit cases in
    /// `integer_switches`. Projections follow case order, then otherwise.
    Switch,
    /// Semantic enum branch; payload indexes logical cases in `variant_switches`.
    /// Projections follow case order, then an otherwise edge.
    VariantSwitch,
    /// Compile-time variant evidence: enum value, proof control; payload is
    /// logical variant. Its control marks scope, never an execution event.
    VariantWitness,
    /// R/S UB requirement: effect,bool -> control,effect. No business value.
    Assume,
    /// Definition-level deferred question; payload indexes `holes`.
    Hole,
    /// Static dispatch deferred until specialization; payload indexes `trait_calls`.
    TraitCall,
    /// Inputs: the region, then one value per region predecessor.
    Phi,
    /// Inputs: effect, then the source return value in R/S. Only L Ignore
    /// returns omit the value after ABI transport selection.
    Return,
    /// Control reaches here only through undefined behaviour or divergence.
    Unreachable,
    /// `payload` indexes the callee table; inputs: effect, arguments.
    /// Produces `(Control, Effect, Value)`.
    Call,
    /// Indirect call: inputs effect,function,args; payload indexes call_abis.
    CallIndirect,
    /// Optimization barrier: effect,value -> control,effect,value.
    Opaque,
    /// `payload` indexes the constant pool.
    Const,
    /// A value read before any definition on some path (poison).
    Undefined,
    /// Rust aggregate value; inputs are logical fields in declaration order.
    Aggregate,
    /// Compact array repetition: one element operand; count is the result Array length.
    /// Payload is zero. A zero-length result does not observe its element.
    Repeat,
    /// Extract a logical field. Payload is the field index.
    Field,
    /// Replace a logical field: inputs old aggregate,value; payload field index.
    InsertField,
    /// Rust enum value; payload variant index, inputs that variant's fields.
    MakeVariant,
    /// Extract the logical variant index, independent of tag/niche encoding.
    VariantOf,
    /// Extract a variant field; payload indexes `variant_fields`.
    /// A different active variant produces poison, not an eager memory read.
    VariantField,
    /// Construct a wide pointer value: inputs data pointer,metadata.
    WidePtr,
    /// Source-level enum discriminant, obtained from the semantic type table.
    Discriminant,
    /// Logical local storage; payload is the source local identity, not a size.
    /// Result is a Rust thin pointer. Storage starts live and uninitialized;
    /// SlotLive/SlotDead refine its lifetime when explicitly present.
    LocalSlot,
    /// Logical field address; payload is a declaration-order field index.
    FieldAddr,
    /// Logical enum field address; payload indexes `variant_fields`.
    VariantFieldAddr,
    /// Pointer indexing: inputs base,index; stride is the result pointee type.
    /// A pointer step preserves the sized source pointee (including arrays);
    /// an array/slice/str place projection selects its immediate element type.
    /// Bounds are checked by source control and memory accesses, not this node.
    IndexAddr,
    /// Pointer retyping without changing its allocation identity or offset.
    PointerCast,
    /// Snapshot read: effect,address -> control,effect,Rust value. Aggregate
    /// fields retain their individual initialization state; only the active
    /// enum payload is interpreted. Payload indexes `memory_partitions`.
    LoadValue,
    /// Snapshot write: effect,address,value -> control,effect. Poison leaves
    /// remain uninitialized rather than poisoning unrelated initialized leaves.
    /// Payload indexes `memory_partitions`.
    StoreValue,
    /// Set an enum's active variant: effect,address,logical variant constant.
    /// Keeps previously written payload storage and its initialization state.
    /// Payload indexes `memory_partitions`.
    SetVariant,
    /// effect,address -> control,effect; activates storage and clears init state.
    /// Remains in L to retain lifetime facts until machine instruction selection.
    SlotLive,
    /// effect,address -> control,effect; ends storage lifetime and clears init state.
    /// Remains in L to retain lifetime facts until machine instruction selection.
    SlotDead,
    /// effect,source,destination,element count -> control,effect. Preserves raw
    /// initialized bytes and provenance; element type comes from source pointee.
    /// No operand encodes a byte size before layout lowering.
    CopyNonOverlapping,
    /// R/S semantic requirement: effect,value -> control,effect, no value result.
    /// Poison in active semantic leaves is UB; raw MaybeUninit bytes and padding
    /// remain legal. No memory access or complete type-validity check is implied.
    /// Publishing S→L erases this requirement before representation demand.
    RequireDefined,
    /// Fixed representation reinterpretation: effect,value -> control,effect,
    /// Rust target value. Invalid target decoding is immediate UB. Source and
    /// target sizes are checked at layout lowering, not guessed in the builder.
    TransmuteValue,
    /// A producer-validated constant representation, not a source scalar.
    /// Payload indexes `constants`; the result type determines storage width
    /// when interpreted/lowered. Widths above 128 bits are not representable.
    ConstRepr,
    Add,
    Sub,
    Mul,
    /// Division and remainder are fixed nodes (they may trap).
    DivSigned,
    DivUnsigned,
    RemSigned,
    RemUnsigned,
    BitAnd,
    BitOr,
    BitXor,
    /// Shift amount taken modulo the bit width of the shifted value.
    /// Ordinary shifts mask their amount; AMOUNT_IN_RANGE instead makes an
    /// out-of-range amount poison. Arithmetic contracts live in payload.
    ShiftLeft,
    ShiftRightArithmetic,
    ShiftRightLogical,
    Negate,
    BitNot,
    /// `payload` is a `ComparePredicate`.
    Compare,
    /// Integer to integer conversion (truncate or extend by the types).
    IntCast,
    /// Address of a frame allocation; payload indexes `stack_slots`.
    StackSlot,
    /// Address of a linker symbol; payload indexes `symbols`.
    SymbolAddress,
    /// Current thread's symbol address: effect -> control,effect,thin pointer.
    /// Payload indexes symbols; unlike SymbolAddress this is fixed in order.
    ThreadLocalAddress,
    PtrOffset,
    /// Fixed memory read: (effect, address) -> (control, effect, value).
    Load,
    /// Fixed memory write: (effect, address, value) -> (control, effect).
    Store,
    /// Whether multiplying the two typed operands overflows their type.
    MulOverflow,
    /// Count bits; kind in low two payload bits, ZERO_POISON in bit 2. Result u32.
    BitCount,
    ByteSwap,
    BitReverse,
    /// hi,lo,amount; direction in bit 0, AMOUNT_IN_RANGE in bit 1.
    FunnelShift,
    SaturatingAdd,
    SaturatingSub,
    /// IEEE-754 floating-point binary operations (`f32`/`f64`).
    FloatAdd,
    FloatSub,
    FloatMul,
    FloatDiv,
    FloatRem,
    /// IEEE-754 sign-bit negation (`f32`/`f64`).
    FloatNeg,
    /// IEEE-754 floating-point comparison; payload is a `FloatPredicate`.
    FloatCompare,
    /// Float/int or float/float conversion (IntToFloat, saturating FloatToInt, FloatToFloat).
    FloatCast,
    /// Target-lowered floating-point intrinsic; payload is a `FloatIntrinsicOp`.
    FloatIntrinsic,
    /// Native 128-bit integer SIMD operation on `u128` bit patterns; payload is `Simd128Op`.
    Simd128,
}

impl Opcode {
    /// Value operations that must be eliminated by layout lowering.
    pub fn is_semantic_value(self) -> bool {
        matches!(
            self,
            Self::Aggregate
                | Self::Repeat
                | Self::Field
                | Self::InsertField
                | Self::MakeVariant
                | Self::VariantOf
                | Self::VariantField
                | Self::WidePtr
                | Self::Discriminant
                | Self::ConstRepr
        )
    }

    /// Storage operations requiring layout lowering. Lifetime markers survive
    /// the boundary and deliberately are not part of this set.
    pub fn is_semantic_memory(self) -> bool {
        matches!(
            self,
            Self::LocalSlot
                | Self::FieldAddr
                | Self::VariantFieldAddr
                | Self::IndexAddr
                | Self::PointerCast
                | Self::LoadValue
                | Self::StoreValue
                | Self::SetVariant
                | Self::CopyNonOverlapping
                | Self::TransmuteValue
        )
    }

    pub fn is_binary_arithmetic(self) -> bool {
        matches!(
            self,
            Self::Add
                | Self::Sub
                | Self::Mul
                | Self::DivSigned
                | Self::DivUnsigned
                | Self::RemSigned
                | Self::RemUnsigned
                | Self::BitAnd
                | Self::BitOr
                | Self::BitXor
                | Self::ShiftLeft
                | Self::ShiftRightArithmetic
                | Self::ShiftRightLogical
        )
    }

    /// Fixed nodes sit on the control skeleton.
    pub fn is_fixed(self) -> bool {
        matches!(
            self,
            Self::Start
                | Self::Region
                | Self::Jump
                | Self::If
                | Self::Switch
                | Self::VariantSwitch
                | Self::Assume
                | Self::TraitCall
                | Self::Return
                | Self::Unreachable
                | Self::Call
                | Self::CallIndirect
                | Self::Opaque
                | Self::RequireDefined
                | Self::LoadValue
                | Self::StoreValue
                | Self::SetVariant
                | Self::SlotLive
                | Self::SlotDead
                | Self::CopyNonOverlapping
                | Self::TransmuteValue
                | Self::ThreadLocalAddress
                | Self::Load
                | Self::Store
                | Self::DivSigned
                | Self::DivUnsigned
                | Self::RemSigned
                | Self::RemUnsigned
        )
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Start => "Start",
            Self::Projection => "Projection",
            Self::Region => "Region",
            Self::Jump => "Jump",
            Self::If => "If",
            Self::Switch => "Switch",
            Self::VariantSwitch => "VariantSwitch",
            Self::VariantWitness => "VariantWitness",
            Self::Assume => "Assume",
            Self::Hole => "Hole",
            Self::TraitCall => "TraitCall",
            Self::Phi => "Phi",
            Self::Return => "Return",
            Self::Unreachable => "Unreachable",
            Self::Call => "Call",
            Self::CallIndirect => "CallIndirect",
            Self::Opaque => "Opaque",
            Self::Const => "Const",
            Self::Undefined => "Undefined",
            Self::Aggregate => "Aggregate",
            Self::Repeat => "Repeat",
            Self::Field => "Field",
            Self::InsertField => "InsertField",
            Self::MakeVariant => "MakeVariant",
            Self::VariantOf => "VariantOf",
            Self::VariantField => "VariantField",
            Self::WidePtr => "WidePtr",
            Self::Discriminant => "Discriminant",
            Self::LocalSlot => "LocalSlot",
            Self::FieldAddr => "FieldAddr",
            Self::VariantFieldAddr => "VariantFieldAddr",
            Self::IndexAddr => "IndexAddr",
            Self::PointerCast => "PointerCast",
            Self::LoadValue => "LoadValue",
            Self::StoreValue => "StoreValue",
            Self::SetVariant => "SetVariant",
            Self::SlotLive => "SlotLive",
            Self::SlotDead => "SlotDead",
            Self::CopyNonOverlapping => "CopyNonOverlapping",
            Self::RequireDefined => "RequireDefined",
            Self::TransmuteValue => "TransmuteValue",
            Self::ConstRepr => "ConstRepr",
            Self::Add => "Add.wrap",
            Self::Sub => "Sub.wrap",
            Self::Mul => "Mul.wrap",
            Self::DivSigned => "Div.signed",
            Self::DivUnsigned => "Div.unsigned",
            Self::RemSigned => "Rem.signed",
            Self::RemUnsigned => "Rem.unsigned",
            Self::BitAnd => "BitAnd",
            Self::BitOr => "BitOr",
            Self::BitXor => "BitXor",
            Self::ShiftLeft => "Shl.mask",
            Self::ShiftRightArithmetic => "Shr.arithmetic.mask",
            Self::ShiftRightLogical => "Shr.logical.mask",
            Self::Negate => "Neg.wrap",
            Self::BitNot => "Not",
            Self::Compare => "Compare",
            Self::IntCast => "Cast.IntToInt",
            Self::StackSlot => "StackSlot",
            Self::SymbolAddress => "SymbolAddress",
            Self::ThreadLocalAddress => "ThreadLocalAddress",
            Self::PtrOffset => "PtrOffset",
            Self::Load => "Load",
            Self::Store => "Store",
            Self::MulOverflow => "MulOverflow",
            Self::BitCount => "BitCount",
            Self::ByteSwap => "ByteSwap",
            Self::BitReverse => "BitReverse",
            Self::FunnelShift => "FunnelShift",
            Self::SaturatingAdd => "SaturatingAdd",
            Self::SaturatingSub => "SaturatingSub",
            Self::FloatAdd => "FloatAdd",
            Self::FloatSub => "FloatSub",
            Self::FloatMul => "FloatMul",
            Self::FloatDiv => "FloatDiv",
            Self::FloatRem => "FloatRem",
            Self::FloatNeg => "FloatNeg",
            Self::FloatCompare => "FloatCompare",
            Self::FloatCast => "FloatCast",
            Self::FloatIntrinsic => "FloatIntrinsic",
            Self::Simd128 => "Simd128",
        }
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloatPredicate {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

impl FloatPredicate {
    pub const ALL: [Self; 6] = [
        Self::Equal,
        Self::NotEqual,
        Self::Less,
        Self::LessEqual,
        Self::Greater,
        Self::GreaterEqual,
    ];

    pub fn from_payload(payload: u32) -> Self {
        Self::ALL[payload as usize]
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Equal => "feq",
            Self::NotEqual => "fne",
            Self::Less => "flt",
            Self::LessEqual => "fle",
            Self::Greater => "fgt",
            Self::GreaterEqual => "fge",
        }
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloatIntrinsicOp {
    Abs,
    Sqrt,
    Floor,
    Ceil,
    Trunc,
    Round,
    RoundTiesEven,
    CopySign,
    MinNum,
    MaxNum,
    Minimum,
    Maximum,
    Fma,
    FloatToIntUnchecked,
}

impl FloatIntrinsicOp {
    pub const ALL: [Self; 14] = [
        Self::Abs,
        Self::Sqrt,
        Self::Floor,
        Self::Ceil,
        Self::Trunc,
        Self::Round,
        Self::RoundTiesEven,
        Self::CopySign,
        Self::MinNum,
        Self::MaxNum,
        Self::Minimum,
        Self::Maximum,
        Self::Fma,
        Self::FloatToIntUnchecked,
    ];

    pub fn from_body(op: kfrc_body::FloatIntrinsic) -> Self {
        match op {
            kfrc_body::FloatIntrinsic::Abs => Self::Abs,
            kfrc_body::FloatIntrinsic::Sqrt => Self::Sqrt,
            kfrc_body::FloatIntrinsic::Floor => Self::Floor,
            kfrc_body::FloatIntrinsic::Ceil => Self::Ceil,
            kfrc_body::FloatIntrinsic::Trunc => Self::Trunc,
            kfrc_body::FloatIntrinsic::Round => Self::Round,
            kfrc_body::FloatIntrinsic::RoundTiesEven => Self::RoundTiesEven,
            kfrc_body::FloatIntrinsic::CopySign => Self::CopySign,
            kfrc_body::FloatIntrinsic::MinNum => Self::MinNum,
            kfrc_body::FloatIntrinsic::MaxNum => Self::MaxNum,
            kfrc_body::FloatIntrinsic::Minimum => Self::Minimum,
            kfrc_body::FloatIntrinsic::Maximum => Self::Maximum,
            kfrc_body::FloatIntrinsic::Fma => Self::Fma,
            kfrc_body::FloatIntrinsic::FloatToIntUnchecked => Self::FloatToIntUnchecked,
        }
    }

    pub fn from_payload(payload: u32) -> Option<Self> {
        Self::ALL.get(payload as usize).copied()
    }

    pub fn arity(self) -> usize {
        match self {
            Self::Abs
            | Self::Sqrt
            | Self::Floor
            | Self::Ceil
            | Self::Trunc
            | Self::Round
            | Self::RoundTiesEven
            | Self::FloatToIntUnchecked => 1,
            Self::CopySign | Self::MinNum | Self::MaxNum | Self::Minimum | Self::Maximum => 2,
            Self::Fma => 3,
        }
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ComparePredicate {
    Equal,
    NotEqual,
    SignedLess,
    SignedLessEqual,
    SignedGreater,
    SignedGreaterEqual,
    UnsignedLess,
    UnsignedLessEqual,
    UnsignedGreater,
    UnsignedGreaterEqual,
}

impl ComparePredicate {
    pub const ALL: [Self; 10] = [
        Self::Equal,
        Self::NotEqual,
        Self::SignedLess,
        Self::SignedLessEqual,
        Self::SignedGreater,
        Self::SignedGreaterEqual,
        Self::UnsignedLess,
        Self::UnsignedLessEqual,
        Self::UnsignedGreater,
        Self::UnsignedGreaterEqual,
    ];

    pub fn from_payload(payload: u32) -> Self {
        Self::ALL[payload as usize]
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Equal => "eq",
            Self::NotEqual => "ne",
            Self::SignedLess => "slt",
            Self::SignedLessEqual => "sle",
            Self::SignedGreater => "sgt",
            Self::SignedGreaterEqual => "sge",
            Self::UnsignedLess => "ult",
            Self::UnsignedLessEqual => "ule",
            Self::UnsignedGreater => "ugt",
            Self::UnsignedGreaterEqual => "uge",
        }
    }
}

/// Inputs live in the extra pool: `inputs[0]` is the start, `inputs[1]` the count.
const FLAG_POOLED_INPUTS: u16 = 1;
const FLAG_DEAD: u16 = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeRecord {
    op: Opcode,
    flags: u16,
    payload: u32,
    inputs: [NodeId; 2],
}

const _: () = assert!(std::mem::size_of::<NodeRecord>() == 16);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ValueType {
    /// A source-language value, never an implicit aggregate address in R/S.
    Rust(TyId),
    /// L-only aggregate snapshot stored at an address for the physical ABI.
    /// This is not a source-language reference to the value.
    LayoutValue(TyId),
    /// Compile-time evidence, never a Rust or machine value.
    Witness,
    Control,
    Effect,
    Tuple(Vec<ValueType>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ValueTypeId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphLevel {
    Rust,
    Specialized,
    Layout,
}

/// A proven memory region, never inferred just from reference mutability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MemoryPartition {
    Unknown,
    /// A LocalSlot identity whose address does not escape this function.
    Local {
        local: u32,
    },
    /// An immutable DataObject, referenced by its entry in `symbols`.
    Const {
        symbol: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphState {
    Building,
    Sealed,
    /// A successful internal pipeline result, accepted by construction without
    /// claiming that the optional whole-graph verifier ran.
    Trusted,
    Verified,
}

impl GraphState {
    pub fn is_ready_for_lowering(self) -> bool {
        matches!(self, Self::Trusted | Self::Verified)
    }
}

/// Rust borrow permission of one direct parameter (RS5.1, RF20/RF21).
///
/// The scope is one execution of the instance body that owns it (the
/// parameter protector). The producer follows the rustc-O contract (D1): the
/// permission is implied by the `noalias`/`readonly`/`dereferenceable`
/// attributes rustc 1.94.1 emits for the same instance when optimizing.
/// `dereferenceable` is the pointee size for sized pointees and `None` for
/// unsized pointees. Layout lowering erases every permission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ArgPermission {
    #[default]
    None,
    /// `&T` with `T: Freeze`: nobody writes the pointee during the call.
    Frozen { dereferenceable: Option<u64> },
    /// `&mut T` with `T: Unpin` under `-Zmutable-noalias`: accesses through
    /// other pointers do not alias the pointee during the call.
    Unique { dereferenceable: Option<u64> },
}

impl ArgPermission {
    pub fn is_frozen(self) -> bool {
        matches!(self, Self::Frozen { .. })
    }

    fn text(self) -> String {
        let bytes = |size: Option<u64>| size.map_or("unsized".to_owned(), |size| size.to_string());
        match self {
            Self::None => "None".to_owned(),
            Self::Frozen { dereferenceable } => format!("Frozen({})", bytes(dereferenceable)),
            Self::Unique { dereferenceable } => format!("Unique({})", bytes(dereferenceable)),
        }
    }
}

/// A direct call target: a function instance by linker symbol.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CallTarget {
    pub symbol: String,
    pub abi: kfrc_body::FunctionAbi,
}

/// Source signature. R never consults physical passing modes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RustSignature {
    pub args: Vec<TyId>,
    pub ret: TyId,
}

/// Questions are deduplicated in deterministic first-use order. A hole is not
/// storage; no query is answered until a reachable consumer demands it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Hole {
    SizeAlign(TyId),
    NeedsDrop(TyId),
    Resolve { item: String, args: Vec<TyId> },
    VariantEncoding(TyId),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TraitCall {
    /// Index of a Resolve hole, never a runtime virtual dispatch.
    pub resolve: u32,
    pub signature: RustSignature,
}

#[derive(Clone, Debug)]
pub struct FunctionGraph {
    pub symbol: String,
    pub abi: kfrc_body::FunctionAbi,
    /// Present exactly for definition-level R graphs.
    pub rust_signature: Option<RustSignature>,
    pub holes: Vec<Hole>,
    pub trait_calls: Vec<TraitCall>,
    pub variant_switches: Vec<Vec<u32>>,
    /// L integer cases, normalized to the discriminant's width. Case order
    /// determines Control projection order; the final projection is default.
    pub integer_switches: Vec<Vec<u128>>,
    records: Vec<NodeRecord>,
    control: Vec<NodeId>,
    types: Vec<ValueTypeId>,
    extra: Vec<NodeId>,
    forward: Vec<NodeId>,
    /// Some live input or control edge may name a forwarded node. Cleared by
    /// `resolve_edges`/`compact`; set by `replace` and by any edit that adds
    /// an edge to an already forwarded node, so an unchanged graph skips the
    /// full edge rewrite.
    unresolved_edges: bool,
    /// Number of records flagged dead, so `ids().count()` needs no scan.
    dead_nodes: u32,
    /// The previous compaction already covered these exact records and edges.
    /// Type/payload metadata and verification do not change their liveness.
    compacted: bool,
    /// An immutable reverse-edge snapshot. All node/edge edits invalidate it;
    /// outstanding snapshots and an unchanged clone may keep sharing its data.
    cached_uses: std::sync::OnceLock<crate::analysis::uses::Uses>,
    /// Only control-skeleton edits invalidate the CFG and lazy dominators.
    /// A direct public `start` edit is checked again when reading the cache.
    cached_control_flow: std::sync::OnceLock<crate::analysis::cfg::ControlFlow>,
    value_types: Vec<ValueType>,
    pub constants: Vec<u128>,
    pub callees: Vec<CallTarget>,
    /// Producer-authenticated runtime identities, kept distinct from an
    /// ordinary function with the same symbol/ABI during callee interning.
    runtime_comparisons: std::collections::BTreeMap<u32, kfrc_body::RuntimeComparison>,
    /// Permissions of S parameters in `Start` order. Empty means all `None`;
    /// R graphs and Layout graphs keep it empty. Kept apart from `abi` so
    /// function-pointer ABI equality is unchanged.
    pub arg_permissions: Vec<ArgPermission>,
    /// RSU-4.2: Permissions of direct reference/`Box` fields inside shallow
    /// value-passed struct or tuple S parameters, keyed by `(parameter, field)`.
    /// Empty in R and Layout graphs.
    pub arg_field_permissions: std::collections::BTreeMap<(usize, u32), ArgPermission>,
    /// Parameter permissions of direct call targets, by callee symbol and call
    /// argument index. A symbol names one instance, so this table survives
    /// callee interning, splicing and lowering-added callees unchanged.
    pub callee_permissions: std::collections::BTreeMap<String, Vec<ArgPermission>>,
    /// Same-crate proofs for direct callees. Each entry carries its source ABI;
    /// consumers must use `callee_attrs` to reject stale signature metadata.
    pub callee_attrs:
        std::collections::BTreeMap<String, crate::analysis::function_attrs::FunctionAttrs>,
    /// Rustc-certified cross-crate callee hints (`noreturn`, `#[cold]`).
    pub callee_hints: std::collections::BTreeMap<String, kfrc_body::CalleeHints>,
    /// Whether this function itself carries `#[cold]` in Rust source.
    pub is_cold: bool,
    pub call_abis: Vec<kfrc_body::FunctionAbi>,
    pub stack_slots: Vec<kfrc_body::SizeAlign>,
    /// L-level physical slot index -> source LocalSlot identity. ABI temporary
    /// slots are absent; lowering preserves this evidence for Local partitions.
    pub stack_slot_locals: kfrc_body::fx_hash::HashMap<u32, u32>,
    /// Temporary Layout proofs for individual physical loads made by typed
    /// enum decoding. Keyed by the original load, never transferred by SSA
    /// forwarding, and discarded before publishing the finished graph.
    pub(crate) enum_tag_load_ranges:
        Option<Box<kfrc_body::fx_hash::HashMap<NodeId, kfrc_body::ScalarValidRange>>>,
    pub symbols: Vec<(String, i64)>,
    pub data_objects: Vec<kfrc_body::DataObject>,
    /// Crate-owned definitions shared by all bodies. `data_objects` contains
    /// only standalone input data or constants introduced by local lowering.
    pub program_data: std::sync::Arc<std::collections::BTreeMap<String, kfrc_body::DataObject>>,
    /// Full-width logical (variant,field) indices for VariantField nodes.
    pub variant_fields: Vec<(u32, u32)>,
    /// Entry zero is always Unknown. Memory operation payloads index this table.
    /// Local and Const entries require corresponding escape/immutability proof.
    pub memory_partitions: Vec<MemoryPartition>,
    pub start: NodeId,
    pub state: GraphState,
    pub level: GraphLevel,
    /// Answers about Rust types (P0: recorded by the Body producer).
    pub oracle: RecordedTypes,
}

impl FunctionGraph {
    pub fn data_object(&self, symbol: &str) -> Option<&kfrc_body::DataObject> {
        self.program_data.get(symbol).or_else(|| {
            self.data_objects
                .iter()
                .find(|object| object.symbol == symbol)
        })
    }

    pub fn data_definitions(&self) -> impl Iterator<Item = &kfrc_body::DataObject> {
        self.data_objects.iter().chain(self.program_data.values())
    }

    pub fn new(
        symbol: impl Into<String>,
        abi: kfrc_body::FunctionAbi,
        oracle: RecordedTypes,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            abi,
            rust_signature: None,
            holes: Vec::new(),
            trait_calls: Vec::new(),
            variant_switches: Vec::new(),
            integer_switches: Vec::new(),
            records: Vec::new(),
            control: Vec::new(),
            types: Vec::new(),
            extra: Vec::new(),
            forward: Vec::new(),
            unresolved_edges: false,
            dead_nodes: 0,
            compacted: false,
            cached_uses: std::sync::OnceLock::new(),
            cached_control_flow: std::sync::OnceLock::new(),
            value_types: Vec::new(),
            constants: Vec::new(),
            callees: Vec::new(),
            runtime_comparisons: std::collections::BTreeMap::new(),
            arg_permissions: Vec::new(),
            arg_field_permissions: std::collections::BTreeMap::new(),
            callee_permissions: std::collections::BTreeMap::new(),
            callee_attrs: std::collections::BTreeMap::new(),
            callee_hints: std::collections::BTreeMap::new(),
            is_cold: false,
            call_abis: Vec::new(),
            stack_slots: Vec::new(),
            stack_slot_locals: kfrc_body::fx_hash::HashMap::default(),
            enum_tag_load_ranges: None,
            symbols: Vec::new(),
            data_objects: Vec::new(),
            program_data: std::sync::Arc::default(),
            variant_fields: Vec::new(),
            memory_partitions: vec![MemoryPartition::Unknown],
            start: NodeId::NONE,
            state: GraphState::Building,
            level: GraphLevel::Specialized,
            oracle,
        }
    }

    /// Construct R without querying or inventing physical argument modes.
    pub fn new_rust(
        symbol: impl Into<String>,
        signature: RustSignature,
        oracle: RecordedTypes,
    ) -> Self {
        let mut graph = Self::new(
            symbol,
            kfrc_body::FunctionAbi {
                args: Vec::new(),
                ret: kfrc_body::PassMode::Ignore,
                c_variadic: false,
            },
            oracle,
        );
        graph.level = GraphLevel::Rust;
        graph.rust_signature = Some(signature);
        graph
    }

    pub fn add_hole(&mut self, hole: Hole) -> u32 {
        if let Some(index) = self.holes.iter().position(|existing| existing == &hole) {
            return index as u32;
        }
        self.invalidate_certificate();
        self.holes.push(hole);
        self.holes.len() as u32 - 1
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Any semantic graph edit revokes verification and internal pipeline trust.
    pub fn invalidate(&mut self) {
        self.compacted = false;
        self.cached_uses.take();
        self.cached_control_flow.take();
        self.invalidate_certificate();
    }

    /// Metadata and verification itself do not change the indexed graph edges.
    pub(crate) fn invalidate_certificate(&mut self) {
        if self.state.is_ready_for_lowering() {
            self.state = GraphState::Sealed;
        }
    }

    /// Scalar operand edits change use lists, but not the control skeleton.
    fn invalidate_values(&mut self) {
        self.compacted = false;
        self.cached_uses.take();
        self.invalidate_certificate();
    }

    fn has_cfg_operands(&self, node: NodeId) -> bool {
        self.op(node) == Opcode::Region
            || (self.op(node) == Opcode::Projection
                && matches!(self.value_type(node), ValueType::Control))
    }

    fn is_cfg_source(&self, node: NodeId) -> bool {
        crate::analysis::cfg::is_control_flow(self, node)
            // Replacing a forwarded id again can redirect raw control edges
            // whose cached source is now the old replacement, not this id.
            || !self.forward[node.index()].is_none()
            || self.cached_control_flow.get().is_some_and(|cfg| {
                cfg.starts_at(node) || !cfg.successors(node).is_empty()
            })
    }

    pub(crate) fn uses(&self) -> crate::analysis::uses::Uses {
        self.cached_uses
            .get_or_init(|| crate::analysis::uses::Uses::build(self))
            .clone()
    }

    /// If false, live operand and control ids already denote their targets.
    /// The forwarding table can still contain aliases for retired ids.
    pub(crate) fn may_have_forwarded_edges(&self) -> bool {
        self.unresolved_edges
    }

    pub(crate) fn control_flow(&self) -> crate::analysis::cfg::ControlFlow {
        let cached = self
            .cached_control_flow
            .get_or_init(|| crate::analysis::cfg::ControlFlow::build(self));
        // `start` is public and may change without an edge edit. Such a view
        // needs its own reachability; restoring the original entry can reuse
        // this cache only while no intervening graph edit invalidated it.
        if cached.starts_at(self.start) {
            cached.clone()
        } else {
            crate::analysis::cfg::ControlFlow::build(self)
        }
    }

    pub fn intern_type(&mut self, ty: ValueType) -> ValueTypeId {
        if let Some(index) = self.value_types.iter().position(|existing| *existing == ty) {
            return ValueTypeId(index as u32);
        }
        self.invalidate_certificate();
        self.value_types.push(ty);
        ValueTypeId(self.value_types.len() as u32 - 1)
    }

    pub fn add_node(
        &mut self,
        op: Opcode,
        control: NodeId,
        inputs: &[NodeId],
        payload: u32,
        ty: ValueType,
    ) -> NodeId {
        self.invalidate_values();
        for &input in inputs {
            self.note_edge(input);
        }
        self.note_edge(control);
        let id = NodeId(self.records.len() as u32);
        let (flags, inline_inputs) = if inputs.len() <= 2 {
            (
                0,
                [
                    inputs.first().copied().unwrap_or(NodeId::NONE),
                    inputs.get(1).copied().unwrap_or(NodeId::NONE),
                ],
            )
        } else {
            let start = self.extra.len() as u32;
            self.extra.extend_from_slice(inputs);
            (
                FLAG_POOLED_INPUTS,
                [NodeId(start), NodeId(inputs.len() as u32)],
            )
        };
        // Up to two inputs inline; a node that later grows (Region, Phi)
        // must be created pooled, see `add_growable_node`.
        let ty = self.intern_type(ty);
        self.records.push(NodeRecord {
            op,
            flags,
            payload,
            inputs: inline_inputs,
        });
        self.control.push(control);
        self.types.push(ty);
        self.forward.push(NodeId::NONE);
        if crate::analysis::cfg::is_control_flow(self, id) {
            self.cached_control_flow.take();
        }
        id
    }

    /// A node whose inputs are filled later (`Region` predecessors, `Phi`
    /// operands): `count` pooled slots initialized to `NONE`.
    pub fn add_growable_node(
        &mut self,
        op: Opcode,
        control: NodeId,
        count: usize,
        payload: u32,
        ty: ValueType,
    ) -> NodeId {
        self.invalidate_values();
        self.note_edge(control);
        let id = NodeId(self.records.len() as u32);
        let start = self.extra.len() as u32;
        self.extra.extend(std::iter::repeat_n(NodeId::NONE, count));
        let ty = self.intern_type(ty);
        self.records.push(NodeRecord {
            op,
            flags: FLAG_POOLED_INPUTS,
            payload,
            inputs: [NodeId(start), NodeId(count as u32)],
        });
        self.control.push(control);
        self.types.push(ty);
        self.forward.push(NodeId::NONE);
        if crate::analysis::cfg::is_control_flow(self, id) {
            self.cached_control_flow.take();
        }
        id
    }

    pub fn op(&self, node: NodeId) -> Opcode {
        self.records[node.index()].op
    }

    pub fn payload(&self, node: NodeId) -> u32 {
        self.records[node.index()].payload
    }

    pub fn control(&self, node: NodeId) -> NodeId {
        self.control[node.index()]
    }

    pub fn value_type(&self, node: NodeId) -> &ValueType {
        &self.value_types[self.types[node.index()].0 as usize]
    }

    pub fn set_value_type(&mut self, node: NodeId, ty: ValueType) {
        let was_control = crate::analysis::cfg::is_control_flow(self, node);
        self.invalidate_certificate();
        let ty = self.intern_type(ty);
        self.types[node.index()] = ty;
        if was_control != crate::analysis::cfg::is_control_flow(self, node) {
            self.cached_control_flow.take();
        }
    }

    pub fn set_opcode(&mut self, node: NodeId, op: Opcode) {
        let old = self.op(node);
        let was_control = crate::analysis::cfg::is_control_flow(self, node);
        self.invalidate_certificate();
        self.compacted = false;
        self.records[node.index()].op = op;
        if old != op
            && (matches!(old, Opcode::Region | Opcode::Projection)
                || matches!(op, Opcode::Region | Opcode::Projection)
                || was_control != crate::analysis::cfg::is_control_flow(self, node))
        {
            self.cached_control_flow.take();
        }
    }

    pub fn set_payload(&mut self, node: NodeId, payload: u32) {
        self.invalidate_certificate();
        self.records[node.index()].payload = payload;
    }

    pub fn set_opcode_payload(&mut self, node: NodeId, op: Opcode, payload: u32) {
        self.set_opcode(node, op);
        self.records[node.index()].payload = payload;
    }

    pub fn intern_variant_field(&mut self, variant: u32, field: u32) -> u32 {
        let key = (variant, field);
        if let Some(index) = self.variant_fields.iter().position(|entry| *entry == key) {
            return index as u32;
        }
        self.invalidate_certificate();
        self.variant_fields.push(key);
        self.variant_fields.len() as u32 - 1
    }

    pub fn intern_memory_partition(&mut self, partition: MemoryPartition) -> u32 {
        if let Some(index) = self
            .memory_partitions
            .iter()
            .position(|entry| *entry == partition)
        {
            return index as u32;
        }
        self.invalidate_certificate();
        self.memory_partitions.push(partition);
        self.memory_partitions.len() as u32 - 1
    }

    pub fn rust_type(&self, node: NodeId) -> Option<TyId> {
        match self.value_type(node) {
            ValueType::Rust(ty) | ValueType::LayoutValue(ty) => Some(*ty),
            _ => None,
        }
    }

    pub fn is_dead(&self, node: NodeId) -> bool {
        self.records[node.index()].flags & FLAG_DEAD != 0
    }

    pub fn inputs(&self, node: NodeId) -> &[NodeId] {
        let record = &self.records[node.index()];
        if record.flags & FLAG_POOLED_INPUTS != 0 {
            let start = record.inputs[0].index();
            &self.extra[start..start + record.inputs[1].index()]
        } else if record.inputs[0].is_none() {
            &[]
        } else if record.inputs[1].is_none() {
            &record.inputs[..1]
        } else {
            &record.inputs
        }
    }

    pub fn input(&self, node: NodeId, index: usize) -> NodeId {
        self.inputs(node)[index]
    }

    pub fn set_input(&mut self, node: NodeId, index: usize, value: NodeId) {
        if self.has_cfg_operands(node) {
            self.invalidate();
        } else {
            self.invalidate_values();
        }
        self.note_edge(value);
        let record = self.records[node.index()];
        if record.flags & FLAG_POOLED_INPUTS == 0 {
            // Setting the first inline input can expose a second one.
            self.note_edge(record.inputs[0]);
            self.note_edge(record.inputs[1]);
        }
        if record.flags & FLAG_POOLED_INPUTS != 0 {
            assert!(
                index < record.inputs[1].index(),
                "pooled input index out of range"
            );
            self.extra[record.inputs[0].index() + index] = value;
        } else {
            assert!(index < 2, "inline nodes have at most two inputs");
            self.records[node.index()].inputs[index] = value;
        }
    }

    /// Replaces an entire operand list, including Region/Phi arity changes.
    /// Structural editors must update related nodes together before verification.
    pub fn set_inputs(&mut self, node: NodeId, inputs: &[NodeId]) {
        if self.has_cfg_operands(node) {
            self.invalidate();
        } else {
            self.invalidate_values();
        }
        for &input in inputs {
            self.note_edge(input);
        }
        let start = self.extra.len();
        self.extra.extend_from_slice(inputs);
        let record = &mut self.records[node.index()];
        record.flags |= FLAG_POOLED_INPUTS;
        record.inputs = [NodeId(start as u32), NodeId(inputs.len() as u32)];
    }

    pub fn set_control(&mut self, node: NodeId, control: NodeId) {
        if crate::analysis::cfg::is_control_flow(self, node) {
            self.invalidate();
        } else {
            self.invalidate_values();
        }
        self.note_edge(control);
        self.control[node.index()] = control;
    }

    /// Records that an edge to `target` exists; a forwarded target leaves an
    /// edge for the next `resolve_edges` to rewrite.
    fn note_edge(&mut self, target: NodeId) {
        if !target.is_none()
            && self
                .forward
                .get(target.index())
                .is_some_and(|next| !next.is_none())
        {
            self.unresolved_edges = true;
        }
    }

    pub fn constant_value(&self, node: NodeId) -> u128 {
        self.constants[self.payload(node) as usize]
    }

    pub fn add_constant(&mut self, bits: u128, ty: TyId) -> NodeId {
        let index = match self.constants.iter().position(|existing| *existing == bits) {
            Some(index) => index,
            None => {
                self.constants.push(bits);
                self.constants.len() - 1
            }
        };
        self.add_node(
            Opcode::Const,
            NodeId::NONE,
            &[],
            index as u32,
            ValueType::Rust(ty),
        )
    }

    pub fn add_repr_constant(&mut self, bits: u128, ty: TyId) -> NodeId {
        let node = self.add_constant(bits, ty);
        self.set_opcode(node, Opcode::ConstRepr);
        node
    }

    /// Permission of S parameter `parameter` (0-based, `Start` projection 2+).
    pub fn arg_permission(&self, parameter: usize) -> ArgPermission {
        self.arg_permissions
            .get(parameter)
            .copied()
            .unwrap_or_default()
    }

    /// Permission of direct field `field` inside shallow aggregate S parameter
    /// `parameter` (0-based, `Start` projection 2+).
    pub fn arg_field_permission(&self, parameter: usize, field: u32) -> ArgPermission {
        self.arg_field_permissions
            .get(&(parameter, field))
            .copied()
            .unwrap_or_default()
    }

    /// Permission of argument `argument` (0-based, after the effect input) of
    /// a direct call through callee table entry `callee`.
    pub fn callee_permission(&self, callee: u32, argument: usize) -> ArgPermission {
        self.callees
            .get(callee as usize)
            .and_then(|target| self.callee_permissions.get(&target.symbol))
            .and_then(|permissions| permissions.get(argument))
            .copied()
            .unwrap_or_default()
    }

    pub fn callee_attrs(
        &self,
        callee: u32,
    ) -> Option<&crate::analysis::function_attrs::FunctionAttrs> {
        let target = self.callees.get(callee as usize)?;
        self.callee_attrs
            .get(&target.symbol)
            .filter(|attrs| attrs.abi == target.abi)
    }

    pub fn add_callee(&mut self, target: CallTarget) -> u32 {
        if let Some(index) = self
            .callees
            .iter()
            .enumerate()
            .position(|(index, existing)| {
                *existing == target && !self.runtime_comparisons.contains_key(&(index as u32))
            })
        {
            return index as u32;
        }
        self.invalidate_certificate();
        self.callees.push(target);
        self.callees.len() as u32 - 1
    }

    /// Intern a comparison whose standard runtime identity and full-range
    /// readable/initialized precondition were established by the producer.
    pub fn add_runtime_comparison(&mut self, comparison: kfrc_body::RuntimeComparison) -> u32 {
        if let Some(index) = self
            .runtime_comparisons
            .iter()
            .find_map(|(&index, &existing)| {
                (existing == comparison && self.runtime_comparison(index) == Some(comparison))
                    .then_some(index)
            })
        {
            return index;
        }
        self.invalidate_certificate();
        let index = self.callees.len() as u32;
        self.callees.push(CallTarget {
            symbol: comparison.symbol().to_owned(),
            abi: comparison.abi(),
        });
        self.runtime_comparisons.insert(index, comparison);
        index
    }

    /// Reject stale authentication if a caller edited the public target table.
    pub fn runtime_comparison(&self, callee: u32) -> Option<kfrc_body::RuntimeComparison> {
        let comparison = *self.runtime_comparisons.get(&callee)?;
        let target = self.callees.get(callee as usize)?;
        (target.symbol == comparison.symbol() && target.abi == comparison.abi())
            .then_some(comparison)
    }

    /// `node` is replaced by `replacement` everywhere (applied by `resolve`
    /// and `compact`).
    pub fn replace(&mut self, node: NodeId, replacement: NodeId) {
        let replacement = self.resolve(replacement);
        if node != replacement {
            if self.is_cfg_source(node) {
                self.invalidate();
            } else {
                self.invalidate_values();
            }
            self.unresolved_edges = true;
            self.forward[node.index()] = replacement;
            self.mark_dead(node);
        }
    }

    fn mark_dead(&mut self, node: NodeId) {
        let flags = &mut self.records[node.index()].flags;
        if *flags & FLAG_DEAD == 0 {
            *flags |= FLAG_DEAD;
            self.dead_nodes += 1;
        }
    }

    /// Retires a node after its users have been rewritten or retired. This does
    /// not erase or renumber its storage; editors own the surrounding invariant.
    pub fn remove_node(&mut self, node: NodeId) {
        if self.is_cfg_source(node) {
            self.invalidate();
        } else {
            self.invalidate_values();
        }
        self.mark_dead(node);
    }

    /// Applies forwarding without renumbering NodeIds. Cached analyses already
    /// resolve these edges and remain valid; only finalization calls `compact`.
    /// Rewrites, in place, every live node's visible inputs and control; a
    /// graph with no forwarded edge since the last call is left untouched.
    pub fn resolve_edges(&mut self) {
        if !self.unresolved_edges {
            debug_assert!(
                self.edges_resolved(),
                "an edge to a forwarded node escaped edge tracking"
            );
            return;
        }
        let mut changed = false;
        for index in 0..self.records.len() {
            let record = self.records[index];
            if record.flags & FLAG_DEAD != 0 {
                continue;
            }
            if record.flags & FLAG_POOLED_INPUTS != 0 {
                let start = record.inputs[0].index();
                for slot in start..start + record.inputs[1].index() {
                    let resolved = self.resolve(self.extra[slot]);
                    if self.extra[slot] != resolved {
                        self.extra[slot] = resolved;
                        changed = true;
                    }
                }
            } else if !record.inputs[0].is_none() {
                // Same visible inputs as `inputs`: slot 1 only after a present slot 0.
                let in0 = self.resolve(record.inputs[0]);
                let in1 = if record.inputs[1].is_none() {
                    record.inputs[1]
                } else {
                    self.resolve(record.inputs[1])
                };
                if in0 != record.inputs[0] || in1 != record.inputs[1] {
                    self.records[index].inputs = [in0, in1];
                    changed = true;
                }
            }
            let control = self.resolve(self.control[index]);
            if self.control[index] != control {
                self.control[index] = control;
                changed = true;
            }
        }
        if changed {
            self.invalidate_certificate();
        }
        self.unresolved_edges = false;
    }

    /// Whether no live node's visible input or control names a forwarded node.
    fn edges_resolved(&self) -> bool {
        self.ids().all(|node| {
            self.inputs(node)
                .iter()
                .chain(std::iter::once(&self.control[node.index()]))
                .all(|&edge| self.resolve(edge) == edge)
        })
    }

    pub fn resolve(&self, mut node: NodeId) -> NodeId {
        while !node.is_none() {
            let next = self.forward[node.index()];
            if next.is_none() {
                break;
            }
            node = next;
        }
        node
    }

    pub fn ids(&self) -> impl Iterator<Item = NodeId> + '_ {
        (0..self.records.len() as u32)
            .map(NodeId)
            .filter(|node| !self.is_dead(*node))
    }

    /// `ids().count()` without the scan: records minus those flagged dead.
    pub fn live_count(&self) -> usize {
        debug_assert_eq!(
            self.records.len() - self.dead_nodes as usize,
            self.ids().count()
        );
        self.records.len() - self.dead_nodes as usize
    }

    /// Rewrites every input through the forwarding table, removes nodes not
    /// reachable from the control skeleton, and renumbers in creation order.
    pub fn compact(&mut self) {
        self.invalidate_certificate();
        self.resolve_edges();
        if self.compacted {
            return;
        }
        self.invalidate();
        let count = self.records.len();
        // All fixed operations are observable roots, including unused trapping
        // arithmetic. CFG transforms retire unreachable roots before compaction.
        let mut live = vec![false; count];
        let mut stack: Vec<NodeId> = self
            .ids()
            .filter(|node| self.op(*node).is_fixed())
            .collect();
        while let Some(node) = stack.pop() {
            if node.is_none() || live[node.index()] {
                continue;
            }
            live[node.index()] = true;
            stack.extend(self.inputs(node).iter().copied());
            stack.push(self.control(node));
        }
        // Keep projections of live multi-result nodes that are themselves
        // used as control (they were reached through `control` above) — and
        // Phis of live regions whose values are used (reached as inputs).
        let mut mapping = vec![NodeId::NONE; count];
        let mut new_index = 0u32;
        for index in 0..count {
            if live[index] && !self.is_dead(NodeId(index as u32)) {
                mapping[index] = NodeId(new_index);
                new_index += 1;
            }
        }
        let remap = |node: NodeId| {
            if node.is_none() {
                node
            } else {
                mapping[node.index()]
            }
        };
        let mut records = Vec::with_capacity(new_index as usize);
        let mut control = Vec::with_capacity(new_index as usize);
        let mut types = Vec::with_capacity(new_index as usize);
        let mut extra = Vec::new();
        for (index, mapped) in mapping.iter().enumerate() {
            if mapped.is_none() {
                continue;
            }
            let node = NodeId(index as u32);
            let mut record = self.records[index];
            if record.flags & FLAG_POOLED_INPUTS != 0 {
                let start = extra.len();
                extra.extend(self.inputs(node).iter().map(|input| remap(*input)));
                record.inputs = [NodeId(start as u32), NodeId((extra.len() - start) as u32)];
            } else {
                let inputs = self.inputs(node);
                record.inputs = [
                    inputs.first().map_or(NodeId::NONE, |input| remap(*input)),
                    inputs.get(1).map_or(NodeId::NONE, |input| remap(*input)),
                ];
            }
            records.push(record);
            control.push(remap(self.control[index]));
            types.push(self.types[index]);
        }
        self.start = remap(self.start);
        if let Some(ranges) = &mut self.enum_tag_load_ranges {
            **ranges = ranges
                .iter()
                .filter_map(|(&load, &range)| {
                    let load = remap(load);
                    (!load.is_none()).then_some((load, range))
                })
                .collect();
        }
        self.forward = vec![NodeId::NONE; records.len()];
        self.unresolved_edges = false;
        self.dead_nodes = 0;
        self.records = records;
        self.control = control;
        self.types = types;
        self.extra = extra;
        self.compacted = true;
    }

    /// Projection `index` of `source`, if one exists.
    pub fn find_projection(&self, source: NodeId, index: u32) -> Option<NodeId> {
        self.ids().find(|node| {
            self.op(*node) == Opcode::Projection
                && self.payload(*node) == index
                && self.inputs(*node).first() == Some(&source)
        })
    }

    pub fn type_text(&self, ty: &ValueType) -> String {
        match ty {
            ValueType::Rust(ty) => self.oracle.describe(*ty),
            ValueType::LayoutValue(ty) => format!("LayoutValue<{}>", self.oracle.describe(*ty)),
            ValueType::Witness => "Witness".to_owned(),
            ValueType::Control => "Control".to_owned(),
            ValueType::Effect => "Effect".to_owned(),
            ValueType::Tuple(elements) => {
                let elements: Vec<String> = elements
                    .iter()
                    .map(|element| self.type_text(element))
                    .collect();
                format!("({})", elements.join(", "))
            }
        }
    }

    /// Stable text dump in the `docs/design/ir/nodes.md` format.
    pub fn dump(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "graph {} ({:?}, {:?}) {{",
            self.symbol, self.level, self.state
        );
        if self
            .arg_permissions
            .iter()
            .any(|permission| *permission != ArgPermission::None)
            || !self.arg_field_permissions.is_empty()
        {
            let mut permissions: Vec<String> = self
                .arg_permissions
                .iter()
                .enumerate()
                .map(|(parameter, permission)| format!("p{parameter}:{}", permission.text()))
                .collect();
            for (&(parameter, field), permission) in &self.arg_field_permissions {
                if *permission != ArgPermission::None {
                    permissions.push(format!("p{parameter}.{field}:{}", permission.text()));
                }
            }
            let _ = writeln!(out, "  permissions {}", permissions.join(" "));
        }
        for node in self.ids() {
            let op = self.op(node);
            let mut head = op.name().to_owned();
            match op {
                op if self.payload(node) != 0 && crate::ArithmeticFlags::allowed(op).is_some() => {
                    let flags = crate::ArithmeticFlags(self.payload(node));
                    let mut name = op.name().trim_end_matches(".wrap");
                    if flags.contains(crate::ArithmeticFlags::AMOUNT_IN_RANGE) {
                        name = name.trim_end_matches(".mask");
                    }
                    let invalid = if flags.valid_for(op) { "" } else { "invalid:" };
                    head = format!("{name}[{invalid}{flags}]");
                }
                Opcode::BitCount | Opcode::FunnelShift => {
                    head = format!("{}[{}]", op.name(), self.payload(node))
                }
                Opcode::Projection => head = format!("Projection[{}]", self.payload(node)),
                Opcode::Switch => {
                    head = match self.integer_switches.get(self.payload(node) as usize) {
                        Some(cases) => format!("Switch{cases:?}"),
                        None => format!("Switch[invalid:{}]", self.payload(node)),
                    };
                }
                Opcode::Field
                | Opcode::InsertField
                | Opcode::MakeVariant
                | Opcode::FieldAddr
                | Opcode::LocalSlot => {
                    head = format!("{}[{}]", op.name(), self.payload(node));
                }
                Opcode::VariantField | Opcode::VariantFieldAddr => {
                    head = match self.variant_fields.get(self.payload(node) as usize) {
                        Some((variant, field)) => format!("{}[{variant},{field}]", op.name()),
                        None => format!("{}[invalid:{}]", op.name(), self.payload(node)),
                    };
                }
                Opcode::LoadValue
                | Opcode::StoreValue
                | Opcode::SetVariant
                | Opcode::SlotLive
                | Opcode::SlotDead
                | Opcode::CopyNonOverlapping => {
                    head = format!("{}[partition:{}]", op.name(), self.payload(node));
                }
                Opcode::Compare => {
                    head = format!(
                        "Compare.{}",
                        ComparePredicate::from_payload(self.payload(node)).name()
                    )
                }
                Opcode::Const => head = format!("Const({})", self.constant_value(node) as i128),
                Opcode::ConstRepr => head = format!("ConstRepr({:#x})", self.constant_value(node)),
                Opcode::Call => {
                    head = format!("Call({})", self.callees[self.payload(node) as usize].symbol)
                }
                _ => {}
            }
            let _ = write!(out, "  {node} = {head}");
            let control = self.control(node);
            if !control.is_none() {
                let _ = write!(out, " ctl={control}");
            }
            let inputs = self.inputs(node);
            if !inputs.is_empty() {
                let inputs: Vec<String> = inputs.iter().map(|input| input.to_string()).collect();
                let _ = write!(out, " ({})", inputs.join(", "));
            }
            let _ = writeln!(out, " : {}", self.type_text(self.value_type(node)));
            if op == Opcode::Call && self.level == GraphLevel::Specialized {
                let callee = self.payload(node);
                let _ = write!(
                    out,
                    "  call_permissions {node} callee={}",
                    self.callees[callee as usize].symbol
                );
                for argument in 0..inputs.len().saturating_sub(1) {
                    let _ = write!(
                        out,
                        " p{argument}:{}",
                        self.callee_permission(callee, argument).text()
                    );
                }
                out.push('\n');
            }
        }
        out.push('}');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph_with_values() -> (FunctionGraph, NodeId, NodeId, NodeId) {
        let mut graph = FunctionGraph::new(
            "edges",
            kfrc_body::FunctionAbi {
                args: Vec::new(),
                ret: kfrc_body::PassMode::Ignore,
                c_variadic: false,
            },
            RecordedTypes::new(),
        );
        let a = graph.add_node(Opcode::Undefined, NodeId::NONE, &[], 0, ValueType::Control);
        let b = graph.add_node(Opcode::Undefined, NodeId::NONE, &[], 1, ValueType::Control);
        let user = graph.add_node(Opcode::Add, NodeId::NONE, &[a, a], 0, ValueType::Control);
        (graph, a, b, user)
    }

    #[test]
    fn resolve_edges_rewrites_forwarded_inputs_and_skips_resolved_graphs() {
        let (mut graph, a, b, user) = graph_with_values();
        graph.state = GraphState::Verified;
        graph.resolve_edges();
        assert_eq!(graph.state, GraphState::Verified, "no forwarding, no edit");
        graph.replace(a, b);
        graph.resolve_edges();
        assert_eq!(graph.inputs(user), &[b, b]);
        assert!(graph.edges_resolved());
    }

    #[test]
    fn edges_added_to_forwarded_nodes_are_resolved() {
        let (mut graph, a, b, user) = graph_with_values();
        graph.replace(a, b);
        graph.resolve_edges();
        // A later edit may still name the forwarded node directly.
        let late = graph.add_node(Opcode::Add, a, &[a], 0, ValueType::Control);
        graph.set_input(user, 1, a);
        graph.resolve_edges();
        assert_eq!(graph.inputs(late), &[b]);
        assert_eq!(graph.control(late), b);
        assert_eq!(graph.inputs(user), &[b, b]);
    }

    #[test]
    fn interned_value_types_keep_their_ids_across_clones() {
        let (mut graph, ..) = graph_with_values();
        let types: Vec<ValueType> = (0..40u32)
            .map(|index| ValueType::Tuple(vec![ValueType::Rust(kfrc_body::TyId(index))]))
            .collect();
        let ids: Vec<_> = types
            .iter()
            .map(|ty| graph.intern_type(ty.clone()))
            .collect();
        let mut copy = graph.clone();
        for (ty, id) in types.iter().zip(&ids) {
            assert_eq!(graph.intern_type(ty.clone()), *id);
            assert_eq!(copy.intern_type(ty.clone()), *id);
        }
        let fresh = ValueType::Tuple(Vec::new());
        assert_eq!(
            copy.intern_type(fresh.clone()).0 as usize,
            copy.value_types.len() - 1
        );
        assert_eq!(
            copy.intern_type(fresh),
            ValueTypeId(copy.value_types.len() as u32 - 1)
        );
        assert_eq!(ids.iter().map(|id| id.0).collect::<Vec<_>>().len(), 40);
    }

    #[test]
    fn setting_a_first_inline_input_exposes_a_tracked_second_input() {
        let (mut graph, a, b, _) = graph_with_values();
        let hidden = graph.add_node(Opcode::Add, NodeId::NONE, &[], 0, ValueType::Control);
        graph.set_input(hidden, 1, a);
        graph.replace(a, b);
        graph.resolve_edges();
        graph.set_input(hidden, 0, b);
        graph.resolve_edges();
        assert_eq!(graph.inputs(hidden), &[b, b]);
    }

    #[test]
    fn repeated_compaction_reuses_storage_but_new_values_and_roots_are_revisited() {
        let (mut graph, a, b, sum) = graph_with_values();
        graph.set_input(sum, 1, b);
        graph.start = graph.add_node(Opcode::Start, NodeId::NONE, &[], 0, ValueType::Control);
        let ret = graph.add_node(Opcode::Return, graph.start, &[sum], 0, ValueType::Control);
        graph.add_node(Opcode::Undefined, NodeId::NONE, &[], 0, ValueType::Effect);
        graph.compact();
        assert_eq!(graph.len(), 5); // Start, return and its three scalar records.
        let records = graph.records.as_ptr();
        let controls = graph.control.as_ptr();
        let types = graph.types.as_ptr();
        graph.state = GraphState::Trusted;
        graph.compact();
        assert_eq!(graph.records.as_ptr(), records);
        assert_eq!(graph.control.as_ptr(), controls);
        assert_eq!(graph.types.as_ptr(), types);
        assert_eq!(graph.state, GraphState::Sealed);

        graph.add_node(Opcode::Undefined, NodeId::NONE, &[], 0, ValueType::Effect);
        graph.compact();
        assert_eq!(graph.len(), 5, "a newly orphaned value is discarded");
        // NodeIds above did not move: only the trailing orphan was removed.
        assert_eq!(graph.inputs(sum), &[a, b]);
        graph.set_input(ret, 0, b);
        graph.compact();
        assert_eq!(graph.len(), 3, "old return inputs cease to be roots");
        let ret = graph
            .ids()
            .find(|&node| graph.op(node) == Opcode::Return)
            .unwrap();
        graph.set_opcode(ret, Opcode::Add);
        graph.compact();
        assert_eq!(graph.len(), 1, "changing a fixed opcode changes liveness");
        assert_eq!(graph.op(graph.start), Opcode::Start);
    }
}
