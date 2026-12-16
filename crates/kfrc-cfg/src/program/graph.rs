//! Single-source-of-truth whole-program symbol & dependency graph (`ProgramGraph`).
//!
//! Zero third-party dependencies (dense `GlobalSymId` `Vec<SymbolNode>` + `kfrc_body::fx_hash`),
//! lossless ELF linkage (`Local`/`Weak`/`Global`/`External { binding: RefBinding }`),
//! stage-aware `FuncStage` (`Sir`/`Lir`/`Encoded`/`Adapter`/`Dropped`), unique `outgoing_refs`,
//! L50 `Pending` inline-asm conservative protection, and L51 weak undefined ref tracking.

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{DataBinding, DataObject, EncodedFunction};
use kfrc_cfg_ir::ir::{ConstData, Function, IrAsmOperand, Opcode, decode_binop, decode_float_intrinsic};
use kfrc_cfg_ir::summary::FunctionSummary;
use kfrc_cfg_ir::{LirFunction, SirFunction, TargetFeatureSet};

use crate::cross_crate::RuntimeRoutineSpec;

/// Globally unique symbol index in `ProgramGraph::nodes` (deterministic traversal order).
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct GlobalSymId(pub u32);

impl GlobalSymId {
    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Binding of an undefined external reference (`SHN_UNDEF`).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum RefBinding {
    Required,
    Weak,
}

/// Lossless ELF symbol linkage & visibility.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum SymbolLinkage {
    /// `STB_LOCAL`
    Local,
    /// `STB_WEAK`: `LinkOnceODR` (`discardable = true`) vs `WeakODR` (`discardable = false`, root)
    Weak { hidden: bool, discardable: bool },
    /// `STB_GLOBAL` (`STV_HIDDEN` / `STV_DEFAULT`)
    Global { hidden: bool },
    /// `SHN_UNDEF` (paired exclusively with `SymbolKind::Extern`, L51)
    External { binding: RefBinding, hidden: bool },
}

/// Zero-dependency 16-bit symbol flags.
#[derive(Copy, Clone, Eq, PartialEq, Default, Hash, Debug)]
pub struct SymbolFlags(pub u16);

impl SymbolFlags {
    pub const EMPTY: Self = Self(0);
    pub const ADDR_TAKEN: u16 = 1 << 0;
    pub const RUST_PRIVATE: u16 = 1 << 1;
    pub const UNNAMED_ADDR: u16 = 1 << 2;
    pub const NO_INLINE: u16 = 1 << 3;
    pub const ALWAYS_INLINE: u16 = 1 << 4;
    pub const HINT_INLINE: u16 = 1 << 5;
    pub const COLD_PRESERVE: u16 = 1 << 6;
    pub const ASM_REFERENCED: u16 = 1 << 7;

    #[inline]
    pub const fn has(self, bit: u16) -> bool {
        (self.0 & bit) != 0
    }

    #[inline]
    pub fn set(&mut self, bit: u16) {
        self.0 |= bit;
    }

    #[inline]
    pub fn clear(&mut self, bit: u16) {
        self.0 &= !bit;
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum SymbolOrigin {
    Defined,
    ImportedReadOnly,
    Synthesized,
}

/// Coverage of inline-assembly symbol references across the linked program (L50).
#[derive(Clone, Debug, Default)]
pub struct AsmRefCoverage {
    /// True if any unit contains raw-text inline asm whose symbol references are not yet
    /// fully resolved into explicit relocations (`Pending` state, L50).
    pub pending: bool,
    /// If true, every defined symbol in the program is conservatively protected against
    /// early DCE, renaming, internalization, and static freezing.
    pub conservative_all: bool,
    /// Specific symbols conservatively protected by pending raw inline asm templates.
    pub protected: HashSet<GlobalSymId>,
}

/// Stage-aware function payload inside `ProgramGraph`.
#[derive(Clone, Debug)]
pub enum FuncStage {
    Sir(SirFunction),
    Lir(LirFunction),
    Encoded(EncodedFunction),
    Adapter {
        code: EncodedFunction,
        owned_data: Vec<DataObject>,
        shard_affinity: Option<GlobalSymId>,
    },
    Dropped,
}

#[derive(Clone, Debug)]
pub struct FuncNode {
    pub summary: Option<FunctionSummary>,
    pub target_features: TargetFeatureSet,
    pub stage: FuncStage,
}

#[derive(Clone, Debug)]
pub enum SymbolKind {
    Func(FuncNode),
    Data(DataObject),
    Runtime(RuntimeRoutineSpec),
    Extern,
}

#[derive(Clone, Debug)]
pub struct SymbolNode {
    pub id: GlobalSymId,
    pub name: String,
    linkage: SymbolLinkage,
    pub origin: SymbolOrigin,
    pub flags: SymbolFlags,
    kind: SymbolKind,
}

impl SymbolNode {
    #[inline]
    pub fn linkage(&self) -> SymbolLinkage {
        self.linkage
    }

    #[inline]
    pub fn kind(&self) -> &SymbolKind {
        &self.kind
    }

    #[inline]
    pub fn kind_mut(&mut self) -> &mut SymbolKind {
        &mut self.kind
    }

    #[inline]
    pub fn is_live(&self) -> bool {
        match &self.kind {
            SymbolKind::Func(f) => !matches!(f.stage, FuncStage::Dropped),
            SymbolKind::Data(_) | SymbolKind::Runtime(_) => true,
            SymbolKind::Extern => false,
        }
    }

    #[inline]
    pub fn is_weak_undefined(&self) -> bool {
        matches!(self.kind, SymbolKind::Extern)
            && matches!(
                self.linkage,
                SymbolLinkage::External {
                    binding: RefBinding::Weak,
                    ..
                }
            )
    }

    #[inline]
    pub fn set_defined_linkage(&mut self, linkage: SymbolLinkage) {
        debug_assert!(
            !matches!(self.kind, SymbolKind::Extern)
                && !matches!(linkage, SymbolLinkage::External { .. }),
            "set_defined_linkage requires a defined node and non-External linkage"
        );
        self.linkage = linkage;
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum RefEdgeKind {
    DirectCall,
    AddressTaken,
    DataReloc,
    AsmRef,
    ImplicitRuntime,
}

#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct RefEdge {
    pub target: String,
    pub kind: RefEdgeKind,
}

/// Read-only view of immutable/module data objects owned by `ProgramGraph`.
#[derive(Clone, Copy)]
pub struct ProgramDataView<'a> {
    graph: &'a ProgramGraph,
}

impl<'a> ProgramDataView<'a> {
    #[inline]
    pub fn get(&self, symbol: &str) -> Option<&'a DataObject> {
        let id = self.graph.by_name.get(symbol).copied()?;
        match self.graph.nodes[id.index()].kind() {
            SymbolKind::Data(obj) => Some(obj),
            _ => None,
        }
    }
}

/// Whole-program symbol graph owning all functions, data objects, runtime specs, and extern refs.
#[derive(Clone, Debug, Default)]
pub struct ProgramGraph {
    pub nodes: Vec<SymbolNode>,
    pub by_name: HashMap<String, GlobalSymId>,
    pub roots: HashSet<GlobalSymId>,
    pub asm_refs: AsmRefCoverage,
    pub opaque_pins: HashSet<GlobalSymId>,
    /// Pillar 7 closed-world CHA table (Backend v3 M3; enforces `LtoScope` degradation).
    pub cha_table: kfrc_cfg_ir::ClosedChaTable,
}

impl ProgramGraph {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn data_view(&self) -> ProgramDataView<'_> {
        ProgramDataView { graph: self }
    }

    #[inline]
    pub fn lookup(&self, name: &str) -> Option<GlobalSymId> {
        self.by_name.get(name).copied()
    }

    #[inline]
    pub fn node(&self, id: GlobalSymId) -> &SymbolNode {
        &self.nodes[id.index()]
    }

    #[inline]
    pub fn node_mut(&mut self, id: GlobalSymId) -> &mut SymbolNode {
        &mut self.nodes[id.index()]
    }

    /// Declare an undefined external reference (`Extern` paired strictly with `External`, L51).
    pub fn declare_extern(
        &mut self,
        name: impl Into<String>,
        binding: RefBinding,
        hidden: bool,
    ) -> GlobalSymId {
        let name = name.into();
        if let Some(&id) = self.by_name.get(&name) {
            let node = &mut self.nodes[id.index()];
            if matches!(node.kind, SymbolKind::Extern)
                && let SymbolLinkage::External {
                    binding: cur_b,
                    hidden: cur_h,
                } = node.linkage
            {
                // A Required ref strengthens a Weak ref.
                let merged_b = if cur_b == RefBinding::Required || binding == RefBinding::Required {
                    RefBinding::Required
                } else {
                    RefBinding::Weak
                };
                node.linkage = SymbolLinkage::External {
                    binding: merged_b,
                    hidden: cur_h && hidden,
                };
            }
            return id;
        }
        let id = GlobalSymId(self.nodes.len() as u32);
        self.by_name.insert(name.clone(), id);
        self.nodes.push(SymbolNode {
            id,
            name,
            linkage: SymbolLinkage::External { binding, hidden },
            origin: SymbolOrigin::Defined,
            flags: SymbolFlags::EMPTY,
            kind: SymbolKind::Extern,
        });
        id
    }

    /// Define (or resolve an existing `Extern` to) a function node with strict strong-beats-weak ELF rules.
    pub fn define_func(
        &mut self,
        name: impl Into<String>,
        linkage: SymbolLinkage,
        origin: SymbolOrigin,
        flags: SymbolFlags,
        func: FuncNode,
    ) -> Result<GlobalSymId, String> {
        if matches!(linkage, SymbolLinkage::External { .. }) {
            return Err("define_func cannot use SymbolLinkage::External".into());
        }
        let name = name.into();
        if let Some(&id) = self.by_name.get(&name) {
            let existing = &mut self.nodes[id.index()];
            match existing.kind {
                SymbolKind::Extern => {
                    existing.linkage = linkage;
                    existing.origin = origin;
                    existing.flags.0 |= flags.0;
                    existing.kind = SymbolKind::Func(func);
                    return Ok(id);
                }
                SymbolKind::Func(_) => {
                    let cur_strong = matches!(existing.linkage, SymbolLinkage::Global { .. });
                    let new_strong = matches!(linkage, SymbolLinkage::Global { .. });
                    if cur_strong && new_strong {
                        return Err(format!("duplicate strong function definition `{name}`"));
                    }
                    if new_strong && !cur_strong {
                        existing.linkage = linkage;
                        existing.origin = origin;
                        existing.flags.0 |= flags.0;
                        existing.kind = SymbolKind::Func(func);
                    }
                    return Ok(id);
                }
                _ => {
                    return Err(format!(
                        "symbol kind conflict redefining `{name}` as function"
                    ));
                }
            }
        }
        let id = GlobalSymId(self.nodes.len() as u32);
        self.by_name.insert(name.clone(), id);
        self.nodes.push(SymbolNode {
            id,
            name,
            linkage,
            origin,
            flags,
            kind: SymbolKind::Func(func),
        });
        Ok(id)
    }

    /// Define (or resolve an existing `Extern` to) a data object with strict strong-beats-weak ELF rules.
    pub fn define_data(
        &mut self,
        obj: DataObject,
        linkage: SymbolLinkage,
        origin: SymbolOrigin,
        mut flags: SymbolFlags,
    ) -> Result<GlobalSymId, String> {
        if matches!(linkage, SymbolLinkage::External { .. }) {
            return Err("define_data cannot use SymbolLinkage::External".into());
        }
        if obj.unnamed_address {
            flags.set(SymbolFlags::UNNAMED_ADDR);
        }
        let name = obj.symbol.clone();
        if let Some(&id) = self.by_name.get(&name) {
            let existing = &mut self.nodes[id.index()];
            match existing.kind {
                SymbolKind::Extern => {
                    existing.linkage = linkage;
                    existing.origin = origin;
                    existing.flags.0 |= flags.0;
                    existing.kind = SymbolKind::Data(obj);
                    return Ok(id);
                }
                SymbolKind::Data(_) => {
                    let cur_strong = matches!(existing.linkage, SymbolLinkage::Global { .. });
                    let new_strong = matches!(linkage, SymbolLinkage::Global { .. });
                    if cur_strong && new_strong {
                        return Err(format!("duplicate strong data definition `{name}`"));
                    }
                    if new_strong && !cur_strong {
                        existing.linkage = linkage;
                        existing.origin = origin;
                        existing.flags.0 |= flags.0;
                        existing.kind = SymbolKind::Data(obj);
                    }
                    return Ok(id);
                }
                _ => {
                    return Err(format!("symbol kind conflict redefining `{name}` as data"));
                }
            }
        }
        let id = GlobalSymId(self.nodes.len() as u32);
        self.by_name.insert(name.clone(), id);
        self.nodes.push(SymbolNode {
            id,
            name,
            linkage,
            origin,
            flags,
            kind: SymbolKind::Data(obj),
        });
        Ok(id)
    }

    /// Define a lazily materialized runtime routine stub (atomic/volatile/clmul).
    pub fn define_runtime(
        &mut self,
        name: impl Into<String>,
        spec: RuntimeRoutineSpec,
    ) -> GlobalSymId {
        let name = name.into();
        if let Some(&id) = self.by_name.get(&name) {
            return id;
        }
        let id = GlobalSymId(self.nodes.len() as u32);
        self.by_name.insert(name.clone(), id);
        self.nodes.push(SymbolNode {
            id,
            name,
            linkage: SymbolLinkage::Local,
            origin: SymbolOrigin::Synthesized,
            flags: SymbolFlags::EMPTY,
            kind: SymbolKind::Runtime(spec),
        });
        id
    }

    /// True if `id` is conservatively protected by unresolved raw inline asm (L50).
    #[inline]
    pub fn is_protected_by_pending_asm(&self, id: GlobalSymId) -> bool {
        self.asm_refs.pending
            && (self.asm_refs.conservative_all || self.asm_refs.protected.contains(&id))
    }

    /// Return all undefined external symbol names carrying `RefBinding::Weak` (L51).
    pub fn weak_undefined_refs(&self) -> HashSet<&str> {
        let mut out = HashSet::default();
        for node in &self.nodes {
            if node.is_weak_undefined() {
                out.insert(node.name.as_str());
            }
        }
        out
    }

    /// Unique single-source edge extractor for reachability, GlobalDCE, `.rodata` harvesting,
    /// `freeze_unwritten_statics`, `ADDR_TAKEN` (L35), and Safe ICF protection.
    pub fn outgoing_refs(&self, id: GlobalSymId) -> Vec<RefEdge> {
        let mut edges = Vec::new();
        match self.nodes[id.index()].kind() {
            SymbolKind::Func(fn_node) => match &fn_node.stage {
                FuncStage::Sir(sir) => collect_ir_outgoing_refs(sir, true, &mut edges),
                FuncStage::Lir(lir) => collect_ir_outgoing_refs(lir, false, &mut edges),
                FuncStage::Encoded(enc) => {
                    for reloc in &enc.relocations {
                        let kind = match reloc.kind {
                            kfrc_body::CodeRelocationKind::Call => RefEdgeKind::DirectCall,
                            _ => RefEdgeKind::AddressTaken,
                        };
                        edges.push(RefEdge {
                            target: reloc.target.clone(),
                            kind,
                        });
                    }
                }
                FuncStage::Adapter {
                    code, owned_data, ..
                } => {
                    for reloc in &code.relocations {
                        edges.push(RefEdge {
                            target: reloc.target.clone(),
                            kind: RefEdgeKind::AddressTaken,
                        });
                    }
                    for obj in owned_data {
                        for reloc in &obj.relocations {
                            edges.push(RefEdge {
                                target: reloc.target.clone(),
                                kind: RefEdgeKind::DataReloc,
                            });
                        }
                    }
                }
                FuncStage::Dropped => {}
            },
            SymbolKind::Data(obj) => {
                for reloc in &obj.relocations {
                    edges.push(RefEdge {
                        target: reloc.target.clone(),
                        kind: RefEdgeKind::DataReloc,
                    });
                }
            }
            SymbolKind::Runtime(_) | SymbolKind::Extern => {}
        }
        edges
    }

    /// Scan all live nodes via `outgoing_refs` to populate `ADDR_TAKEN` & `ASM_REFERENCED` flags (L35/L50).
    pub fn refresh_symbol_flags(&mut self) {
        let mut addr_taken_ids: Vec<GlobalSymId> = Vec::new();
        let mut asm_ref_ids: Vec<GlobalSymId> = Vec::new();
        for i in 0..self.nodes.len() {
            let id = GlobalSymId(i as u32);
            if !self.nodes[i].is_live() {
                continue;
            }
            // Check L50 pending raw inline asm templates in IR functions.
            let is_pending = match self.nodes[i].kind() {
                SymbolKind::Func(f) => match &f.stage {
                    FuncStage::Sir(sir) => has_pending_raw_asm_template(sir),
                    FuncStage::Lir(lir) => has_pending_raw_asm_template(lir),
                    _ => false,
                },
                _ => false,
            };
            if is_pending {
                self.asm_refs.pending = true;
                self.asm_refs.conservative_all = true;
            }
            for edge in self.outgoing_refs(id) {
                if let Some(tid) = self.lookup(&edge.target) {
                    match edge.kind {
                        RefEdgeKind::AddressTaken | RefEdgeKind::DataReloc => {
                            addr_taken_ids.push(tid);
                        }
                        RefEdgeKind::AsmRef => {
                            asm_ref_ids.push(tid);
                            addr_taken_ids.push(tid);
                        }
                        RefEdgeKind::DirectCall | RefEdgeKind::ImplicitRuntime => {}
                    }
                }
            }
        }
        for tid in addr_taken_ids {
            self.nodes[tid.index()].flags.set(SymbolFlags::ADDR_TAKEN);
        }
        for tid in asm_ref_ids {
            self.nodes[tid.index()]
                .flags
                .set(SymbolFlags::ASM_REFERENCED);
            self.roots.insert(tid);
        }
    }
}

/// Extract all outgoing symbol references from an S-IR or L-IR `Function` (`program-graph.md` §2).
pub(crate) fn collect_ir_outgoing_refs(
    func: &Function,
    include_sir_implicit: bool,
    out: &mut Vec<RefEdge>,
) {
    for c in &func.consts {
        if let ConstData::SymbolAddress { symbol, .. } = c
            && let Some(name) = func.symbols.get(symbol.index())
        {
            out.push(RefEdge {
                target: name.clone(),
                kind: RefEdgeKind::AddressTaken,
            });
        }
    }
    for asm in &func.inline_asms {
        for op in &asm.operands {
            if let IrAsmOperand::SymFn(sym) | IrAsmOperand::SymStatic(sym) = op {
                out.push(RefEdge {
                    target: sym.clone(),
                    kind: RefEdgeKind::AsmRef,
                });
            }
        }
    }
    for blk in &func.blocks {
        for &v in &blk.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Call => {
                    if let Some(c) = func.callees.get(rec.aux as usize) {
                        if c.symbol.starts_with("__kfrc_x86_asm_") {
                            // Synthetic inline-asm wrapper: do NOT treat wrapper name as extern;
                            // mark any SymbolAddress argument as ASM_REFERENCED!
                            for &raw in func.extra_slice(rec.a, rec.b) {
                                let av = kfrc_cfg_ir::ir::ValueId(raw);
                                if av.index() < func.num_insts() {
                                    let ar = func.inst(av);
                                    if ar.op == Opcode::Const
                                        && let Some(ConstData::SymbolAddress { symbol, .. }) =
                                            func.consts.get(ar.aux as usize)
                                        && let Some(name) = func.symbols.get(symbol.index())
                                    {
                                        out.push(RefEdge {
                                            target: name.clone(),
                                            kind: RefEdgeKind::AsmRef,
                                        });
                                    } else if ar.op == Opcode::SymbolAddr
                                        && let Some(name) = func.symbols.get(ar.aux as usize)
                                    {
                                        out.push(RefEdge {
                                            target: name.clone(),
                                            kind: RefEdgeKind::AsmRef,
                                        });
                                    }
                                }
                            }
                        } else {
                            out.push(RefEdge {
                                target: c.symbol.clone(),
                                kind: RefEdgeKind::DirectCall,
                            });
                        }
                    }
                }
                Opcode::SymbolAddr | Opcode::TlsAddr => {
                    if let Some(name) = func.symbols.get(rec.aux as usize) {
                        out.push(RefEdge {
                            target: name.clone(),
                            kind: RefEdgeKind::AddressTaken,
                        });
                    }
                }
                Opcode::HeapAlloc if include_sir_implicit => {
                    let sym = if rec.aux == 1 {
                        "__rust_alloc_zeroed"
                    } else {
                        "__rust_alloc"
                    };
                    out.push(RefEdge {
                        target: sym.to_owned(),
                        kind: RefEdgeKind::ImplicitRuntime,
                    });
                }
                Opcode::HeapFree if include_sir_implicit => {
                    out.push(RefEdge {
                        target: "__rust_dealloc".to_owned(),
                        kind: RefEdgeKind::ImplicitRuntime,
                    });
                }
                Opcode::CopyBytes if include_sir_implicit => {
                    out.push(RefEdge {
                        target: "memcpy".to_owned(),
                        kind: RefEdgeKind::ImplicitRuntime,
                    });
                }
                Opcode::FloatIntrinsic if include_sir_implicit => {
                    let intr = decode_float_intrinsic(rec.aux);
                    let is_f32 = matches!(
                        func.types.shape(func.ty(v)),
                        kfrc_body::TypeShape::Float { bits: 32 }
                    );
                    let libm = match (intr, is_f32) {
                        (kfrc_body::FloatIntrinsic::Floor, true) => Some("floorf"),
                        (kfrc_body::FloatIntrinsic::Floor, false) => Some("floor"),
                        (kfrc_body::FloatIntrinsic::Ceil, true) => Some("ceilf"),
                        (kfrc_body::FloatIntrinsic::Ceil, false) => Some("ceil"),
                        (kfrc_body::FloatIntrinsic::Trunc, true) => Some("truncf"),
                        (kfrc_body::FloatIntrinsic::Trunc, false) => Some("trunc"),
                        (kfrc_body::FloatIntrinsic::Round, true) => Some("roundf"),
                        (kfrc_body::FloatIntrinsic::Round, false) => Some("round"),
                        (kfrc_body::FloatIntrinsic::RoundTiesEven, true) => Some("rintf"),
                        (kfrc_body::FloatIntrinsic::RoundTiesEven, false) => Some("rint"),
                        (kfrc_body::FloatIntrinsic::Fma, true) => Some("fmaf"),
                        (kfrc_body::FloatIntrinsic::Fma, false) => Some("fma"),
                        _ => None,
                    };
                    if let Some(sym) = libm {
                        out.push(RefEdge {
                            target: sym.to_owned(),
                            kind: RefEdgeKind::ImplicitRuntime,
                        });
                    }
                }
                Opcode::BinOp if include_sir_implicit => {
                    let bop = decode_binop(rec.aux);
                    if matches!(bop, kfrc_body::BinaryOp::Rem)
                        && let kfrc_body::TypeShape::Float { bits } = func.types.shape(func.ty(v))
                    {
                        out.push(RefEdge {
                            target: if *bits == 32 { "fmodf" } else { "fmod" }.to_owned(),
                            kind: RefEdgeKind::ImplicitRuntime,
                        });
                    } else if matches!(
                        bop,
                        kfrc_body::BinaryOp::Div | kfrc_body::BinaryOp::DivExact | kfrc_body::BinaryOp::Rem
                    ) && let Some((128, signed)) = func.scalar_int_info(func.ty(v))
                    {
                        let sym = match (bop, signed) {
                            (kfrc_body::BinaryOp::Rem, false) => "__umodti3",
                            (kfrc_body::BinaryOp::Rem, true) => "__modti3",
                            (_, false) => "__udivti3",
                            (_, true) => "__divti3",
                        };
                        out.push(RefEdge {
                            target: sym.to_owned(),
                            kind: RefEdgeKind::ImplicitRuntime,
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

/// Detect whether `func` contains raw inline-assembly template text that could reference
/// symbols directly in text (not represented as structured `SymFn`/`SymStatic` operands, L50).
pub fn has_pending_raw_asm_template(func: &Function) -> bool {
    for asm in &func.inline_asms {
        for piece in &asm.template {
            if let kfrc_body::AsmTemplatePiece::Str(s) = piece {
                // Any RIP-relative / call / jmp / lea text referencing a symbol outside
                // register names or numeric local labels (`1f`/`1b`) is conservatively `Pending`.
                let lowered = s.to_ascii_lowercase();
                if lowered.contains("(%rip)")
                    || lowered.contains("call ")
                    || lowered.contains("callq ")
                    || lowered.contains("jmp ")
                    || lowered.contains("lea ")
                    || lowered.contains("leaq ")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Alpha-rename all `STB_LOCAL` function and data symbols in a crate unit before merging
/// into a flat whole-program `ProgramGraph`, rewriting every IR reference (`callees`, `symbols`,
/// `inline_asms`, `data_objects`) and `DataObject::relocations` atomically (`program-graph.md` §4).
///
/// Returns `Err` if any function in the unit has `Pending` raw inline-assembly templates that
/// could reference local symbols by raw text without rewritable relocations (L50).
pub fn alpha_rename_unit_locals(
    crate_id: u64,
    unit_index: usize,
    local_fn_names: &HashSet<String>,
    fns: &mut HashMap<String, Function>,
    data: &mut HashMap<String, DataObject>,
) -> Result<HashMap<String, String>, String> {
    // L50: If any function has unresolved raw-text asm templates, refuse renaming local symbols
    // unless there are zero local symbols to rename.
    let mut rename_map: HashMap<String, String> = HashMap::default();
    let prefix = format!("__kfrc_loc_{crate_id:016x}_{unit_index}_");

    let mut fn_keys: Vec<String> = fns.keys().cloned().collect();
    fn_keys.sort();
    for name in &fn_keys {
        if local_fn_names.contains(name) && !name.starts_with(&prefix) {
            rename_map.insert(name.clone(), format!("{prefix}{name}"));
        }
    }
    let mut data_keys: Vec<String> = data.keys().cloned().collect();
    data_keys.sort();
    for name in &data_keys {
        if data[name].binding == DataBinding::Local && !name.starts_with(&prefix) {
            rename_map.insert(name.clone(), format!("{prefix}{name}"));
        }
    }
    if rename_map.is_empty() {
        return Ok(rename_map);
    }
    if fns.values().any(has_pending_raw_asm_template) {
        return Err(
            "L50: cannot safely alpha-rename STB_LOCAL symbols in unit with Pending raw inline asm"
                .into(),
        );
    }

    // Rewrite functions & their internal references.
    let old_fns = std::mem::take(fns);
    for (old_name, mut func) in old_fns {
        let new_name = rename_map
            .get(&old_name)
            .cloned()
            .unwrap_or(old_name);
        func.symbol = new_name.clone();
        for c in &mut func.callees {
            if let Some(rn) = rename_map.get(&c.symbol) {
                c.symbol = rn.clone();
            }
        }
        for s in &mut func.symbols {
            if let Some(rn) = rename_map.get(s) {
                *s = rn.clone();
            }
        }
        for asm in &mut func.inline_asms {
            for op in &mut asm.operands {
                match op {
                    IrAsmOperand::SymFn(s) | IrAsmOperand::SymStatic(s) => {
                        if let Some(rn) = rename_map.get(s) {
                            *s = rn.clone();
                        }
                    }
                    _ => {}
                }
            }
        }
        for obj in &mut func.data_objects {
            if let Some(rn) = rename_map.get(&obj.symbol) {
                obj.symbol = rn.clone();
            }
            for r in &mut obj.relocations {
                if let Some(rn) = rename_map.get(&r.target) {
                    r.target = rn.clone();
                }
            }
        }
        fns.insert(new_name, func);
    }

    // Rewrite module data objects & their relocations.
    let old_data = std::mem::take(data);
    for (old_name, mut obj) in old_data {
        let new_name = rename_map
            .get(&old_name)
            .cloned()
            .unwrap_or(old_name);
        obj.symbol = new_name.clone();
        for r in &mut obj.relocations {
            if let Some(rn) = rename_map.get(&r.target) {
                r.target = rn.clone();
            }
        }
        data.insert(new_name, obj);
    }

    Ok(rename_map)
}

impl ProgramGraph {
    /// Run whole-program lightweight IPSCCP (`IpLattice`) + Pillar 7 `ClosedChaTable`
    /// devirtualization directly across all live S-IR nodes in `self` (`Backend v3` M3).
    ///
    /// Strictly respects `self.cha_table.scope` (`WholeProgramFat` / `ThinImport` / `SingleCrate`)
    /// and protects roots, exported globals, and `ADDR_TAKEN` symbols from closed-world parameter
    /// specialization.
    pub fn run_ipsccp_and_cha(&mut self) -> (crate::opt::module_opt::IpcpStats, crate::opt::devirt::DevirtStats) {
        let mut s_irs: HashMap<String, Function> = HashMap::default();
        let mut internal_symbols: HashSet<String> = HashSet::default();
        let mut address_taken: HashSet<String> = HashSet::default();
        let mut root_symbols = std::collections::BTreeSet::new();
        let mut module_data: HashMap<String, DataObject> = HashMap::default();
        let mut sym_to_id: HashMap<String, GlobalSymId> = HashMap::default();

        // Only S-IR bodies participate in the lattice. A direct call from
        // L-IR or a relocation in encoded code is an unknown input even
        // when the callee's address is never taken. Keep this exclusion
        // local to IPSCCP; it does not change symbol identity or liveness.
        let mut raw_asm = false;
        for node in self.nodes.iter().filter(|n| n.is_live()) {
            let scanned = matches!(node.kind(),
                SymbolKind::Func(f) if matches!(f.stage, FuncStage::Sir(_)));
            if self.opaque_pins.contains(&node.id)
                || self.is_protected_by_pending_asm(node.id)
                || node.origin == SymbolOrigin::ImportedReadOnly
                || node.flags.has(SymbolFlags::ASM_REFERENCED)
            {
                root_symbols.insert(node.name.clone());
            }
            for edge in self.outgoing_refs(node.id) {
                if !scanned || edge.kind != RefEdgeKind::DirectCall {
                    root_symbols.insert(edge.target);
                }
            }
            if let SymbolKind::Func(f) = node.kind() {
                let body: &Function = match &f.stage {
                    FuncStage::Sir(sir) => sir,
                    FuncStage::Lir(lir) => lir,
                    _ => continue,
                };
                raw_asm |= has_pending_raw_asm_template(body);
                for obj in &body.data_objects {
                    root_symbols.extend(obj.relocations.iter().map(|r| r.target.clone()));
                }
            }
        }

        for node in &mut self.nodes {
            if raw_asm || self.roots.contains(&node.id) {
                root_symbols.insert(node.name.clone());
            }
            if node.flags.has(SymbolFlags::ADDR_TAKEN) {
                address_taken.insert(node.name.clone());
            }
            match &mut node.kind {
                SymbolKind::Data(obj) => {
                    module_data.insert(node.name.clone(), obj.clone());
                }
                SymbolKind::Func(fnode) => {
                    if matches!(node.linkage, SymbolLinkage::Local)
                        || (self.cha_table.scope.is_closed_world()
                            && node.flags.has(SymbolFlags::RUST_PRIVATE)
                            && !self.roots.contains(&node.id))
                    {
                        internal_symbols.insert(node.name.clone());
                    }
                    if matches!(fnode.stage, FuncStage::Sir(_)) {
                        let placeholder = FuncStage::Dropped;
                        if let FuncStage::Sir(sir) = std::mem::replace(&mut fnode.stage, placeholder)
                        {
                            sym_to_id.insert(node.name.clone(), node.id);
                            s_irs.insert(node.name.clone(), sir.into_inner());
                        }
                    }
                }
                SymbolKind::Runtime(_) | SymbolKind::Extern => {}
            }
        }

        let scope = self.cha_table.scope;
        let data_ref = (!module_data.is_empty()).then_some(&module_data);
        let ipcp_stats = crate::opt::module_opt::run_module_ipsccp(
            &mut s_irs,
            &internal_symbols,
            &address_taken,
            Some(&root_symbols),
            data_ref,
            Some(&mut self.cha_table),
            scope,
        );

        let mut total_devirt = crate::opt::devirt::DevirtStats::default();
        let cha_opt = (!self.cha_table.is_empty()).then_some(&self.cha_table);
        for func in s_irs.values_mut() {
            let dv = crate::opt::devirt::run_devirt_with_cha(func, data_ref, cha_opt);
            total_devirt.calls_devirtualized += dv.calls_devirtualized;
            total_devirt.calls_pruned_uninhabited += dv.calls_pruned_uninhabited;
            total_devirt.calls_speculated += dv.calls_speculated;
            total_devirt.vtable_loads_folded += dv.vtable_loads_folded;
            total_devirt.uniform_params_replaced += dv.uniform_params_replaced;
        }

        for (name, func) in s_irs {
            if let Some(&id) = sym_to_id.get(&name)
                && let SymbolKind::Func(fnode) = &mut self.nodes[id.index()].kind
            {
                fnode.summary = Some(FunctionSummary::compute(&func));
                fnode.stage = FuncStage::Sir(SirFunction::new(func));
            }
        }

        (ipcp_stats, total_devirt)
    }
}
