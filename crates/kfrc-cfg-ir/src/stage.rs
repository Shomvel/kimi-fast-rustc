//! Compile-time stage isolation between L1 Semantic IR (`SirFunction`) and
//! L2 Lowered Machine-SSA IR (`LirFunction`).
//!
//! - `SirFunction(FunctionData)`: may hold high-level Rust semantic opcodes
//!   (`MakeVariant`, `Field`, `UpdateField`, `MakeAggregate`, `BoundsCheck`,
//!   `HeapAlloc`, `HeapFree`, `Escape`, `Assume`, slices).
//! - `LirFunction(FunctionData)`: can ONLY be constructed through
//!   [`LirFunction::try_seal`], which unconditionally runs [`verify_lir_data`]
//!   (in both debug and release builds, regardless of diagnostic flags — L49).
//!   `LirFunction` intentionally does NOT implement `DerefMut`: any L-IR pass
//!   that mutates opcodes, types, or CFG edges must consume the seal via
//!   [`LirFunction::into_unsealed`] and re-seal via [`LirFunction::try_seal`].

use std::ops::{Deref, DerefMut};

use crate::ir::FunctionData;
use crate::verify::{VerifyError, verify_lir_data, verify_sir_data};

/// L1 Semantic IR function (pre-lowering).
#[derive(Clone, Debug)]
pub struct SirFunction(FunctionData);

impl SirFunction {
    #[inline]
    pub fn new(data: FunctionData) -> Self {
        Self(data)
    }

    #[inline]
    pub fn into_inner(self) -> FunctionData {
        self.0
    }

    #[inline]
    pub fn as_data(&self) -> &FunctionData {
        &self.0
    }

    #[inline]
    pub fn as_data_mut(&mut self) -> &mut FunctionData {
        &mut self.0
    }

    /// Run full S-IR verification on this function.
    pub fn verify(&self) -> Result<(), VerifyError> {
        verify_sir_data(&self.0)
    }
}

impl From<FunctionData> for SirFunction {
    #[inline]
    fn from(data: FunctionData) -> Self {
        Self(data)
    }
}

impl std::borrow::Borrow<FunctionData> for SirFunction {
    #[inline]
    fn borrow(&self) -> &FunctionData {
        &self.0
    }
}

impl Deref for SirFunction {
    type Target = FunctionData;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SirFunction {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// L2 Lowered Machine-SSA IR function (verified & sealed for `kfrc-cfg-x64`).
///
/// Intentionally does NOT implement `DerefMut` (L49): all mutations must go
/// through [`LirFunction::into_unsealed`] followed by [`LirFunction::try_seal`].
#[derive(Clone, Debug)]
pub struct LirFunction(FunctionData);

impl LirFunction {
    /// Validate all L-IR invariants (including zero S-IR-only opcodes, SSA/type/bank
    /// soundness, and `simd_legality` target-feature gating) and seal `data` into a
    /// backend-ready `LirFunction`.
    ///
    /// Runs unconditionally in both debug and release builds (L49).
    pub fn try_seal(data: FunctionData) -> Result<Self, VerifyError> {
        verify_lir_data(&data)?;
        Ok(Self(data))
    }

    /// Consume the seal to perform L-IR edits (e.g., `merge_parameterized_functions`,
    /// `run_module_fastpath`). The modified `FunctionData` must pass [`Self::try_seal`]
    /// again before entering `kfrc-cfg-x64`.
    #[inline]
    pub fn into_unsealed(self) -> FunctionData {
        self.0
    }

    #[inline]
    pub fn as_data(&self) -> &FunctionData {
        &self.0
    }
}

impl std::borrow::Borrow<FunctionData> for LirFunction {
    #[inline]
    fn borrow(&self) -> &FunctionData {
        &self.0
    }
}

impl Deref for LirFunction {
    type Target = FunctionData;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
