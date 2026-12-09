//! Pillar 7 Closed-World Class Hierarchy Analysis (`ClosedChaTable`) & 3-State LTO Scope
//! (`Backend v3` M3, `rustc-codesign.md` §3 & §5).
//!
//! Enforces the Fat / Thin / Non-LTO degradation contract:
//! - Under `LtoScope::WholeProgramFat`, all closed-world CHA resolutions apply.
//! - Under `LtoScope::ThinImport` or `LtoScope::SingleCrate`, only `crate_private == true`
//!   trait/vtable resolutions are active; public/external traits safely degrade to `Open`.

use kfrc_body::fx_hash::HashMap;

/// Compile-time LTO visibility scope governing whole-program CHA and IPSCCP legality
/// (`rustc-codesign.md` §5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LtoScope {
    /// Single-crate / incremental compilation (`inmem_lto=off`): closed-world assumptions
    /// apply strictly to crate-private traits and crate-internal non-exported symbols.
    #[default]
    SingleCrate,
    /// Thin-Import (`rlib` + `inmem_lto=thin`): crate-private CHA & crate-local IPSCCP
    /// with read-only imported cross-crate summaries.
    ThinImport,
    /// Whole-program Fat LTO (`bin` + `inmem_lto=fat/auto`): full closed-world CHA and
    /// whole-program IPSCCP across all internal non-root symbols.
    WholeProgramFat,
}

impl LtoScope {
    #[inline]
    pub const fn is_closed_world(self) -> bool {
        matches!(self, Self::WholeProgramFat)
    }
}

/// Pillar 7 closed-world CHA resolution for a `dyn Trait` dispatch site or vtable slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChaResolution {
    /// Zero live concrete implementations exist: the indirect call site is unreachable.
    Uninhabited {
        crate_private: bool,
    },
    /// Exactly one live concrete implementation exists: statically devirtualize to `Call`.
    SingleImpl {
        method_symbol: String,
        crate_private: bool,
    },
    /// 2..=3 concrete implementations exist: eligible for Tier 2 hot-loop speculative
    /// pointer/vtable comparison guard + direct fast-path call with indirect fallback.
    SmallImplSet {
        /// `(vtable_or_fn_symbol, method_symbol)` pairs. When `compare_vtable` is `true`,
        /// compare the traced vtable pointer against `pair.0`; otherwise compare the loaded
        /// function pointer directly against `pair.1`.
        targets: Vec<(String, String)>,
        compare_vtable: bool,
        crate_private: bool,
    },
    /// Open world or >3 implementations: keep as `CallIndirect`.
    Open,
}

impl ChaResolution {
    /// Enforce the Fat / Thin / SingleCrate 3-state LTO degradation contract.
    ///
    /// Non-`crate_private` closed-world facts safely degrade to `Open` unless `scope`
    /// is `LtoScope::WholeProgramFat`.
    #[inline]
    pub fn effective(&self, scope: LtoScope) -> &Self {
        if scope.is_closed_world() {
            return self;
        }
        match self {
            Self::Uninhabited { crate_private: true }
            | Self::SingleImpl {
                crate_private: true,
                ..
            }
            | Self::SmallImplSet {
                crate_private: true,
                ..
            } => self,
            _ => &Self::Open,
        }
    }
}

/// Read-only Pillar 7 CHA resolution table carried from `Shomvel/rustc` (or Stock `rustc`
/// closed-world IPSCCP fallback) into `ProgramGraph` and `kfrc-cfg-opt::devirt`.
#[derive(Clone, Debug, Default)]
pub struct ClosedChaTable {
    pub scope: LtoScope,
    /// Per-callsite resolutions keyed by `(caller_symbol, indirect_call_ordinal)` where
    /// `indirect_call_ordinal` is the 0-based index of the `CallIndirect` instruction in
    /// the function's RPO instruction order.
    pub by_callsite: HashMap<(String, u32), ChaResolution>,
    /// Per-vtable-slot resolutions keyed by `(vtable_symbol, byte_offset)`.
    pub by_vtable_slot: HashMap<(String, u32), ChaResolution>,
}

impl ClosedChaTable {
    #[inline]
    pub fn with_scope(scope: LtoScope) -> Self {
        Self {
            scope,
            by_callsite: HashMap::default(),
            by_vtable_slot: HashMap::default(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.by_callsite.is_empty() && self.by_vtable_slot.is_empty()
    }

    /// Insert a callsite-keyed CHA resolution.
    pub fn insert_callsite(
        &mut self,
        caller_symbol: impl Into<String>,
        indirect_ordinal: u32,
        resolution: ChaResolution,
    ) {
        self.by_callsite
            .insert((caller_symbol.into(), indirect_ordinal), resolution);
    }

    /// Insert a vtable-slot-keyed CHA resolution.
    pub fn insert_vtable_slot(
        &mut self,
        vtable_symbol: impl Into<String>,
        slot_byte_offset: u32,
        resolution: ChaResolution,
    ) {
        self.by_vtable_slot
            .insert((vtable_symbol.into(), slot_byte_offset), resolution);
    }

    /// Resolve a `CallIndirect` site respecting `self.scope` (Fat / Thin / SingleCrate).
    pub fn resolve_callsite<'a>(
        &'a self,
        caller_symbol: &str,
        indirect_ordinal: u32,
        vtable_slot: Option<(&str, u32)>,
    ) -> &'a ChaResolution {
        if let Some(res) = self
            .by_callsite
            .get(&(caller_symbol.to_owned(), indirect_ordinal))
        {
            let eff = res.effective(self.scope);
            if !matches!(eff, ChaResolution::Open) {
                return eff;
            }
        }
        if let Some((vt_sym, off)) = vtable_slot
            && let Some(res) = self.by_vtable_slot.get(&(vt_sym.to_owned(), off))
        {
            let eff = res.effective(self.scope);
            if !matches!(eff, ChaResolution::Open) {
                return eff;
            }
        }
        &ChaResolution::Open
    }
}
