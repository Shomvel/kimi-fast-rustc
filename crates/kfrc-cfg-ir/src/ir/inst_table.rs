//! Side-column semantic facts and instruction table definitions (16B `InstRec` + `tys` + `facts` SoA).

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ValueFact {
    #[default]
    Unknown,
    /// Exact constant scalar bits.
    Const(u64),
    /// Unsigned inclusive integer range `[min, max]`.
    UnsignedRange { min: u64, max: u64 },
    /// Enum value is statically known to hold this active variant index.
    KnownVariant(u32),
    /// Pointer or reference is proven non-null.
    NonNull,
}
