//! Route C: Single-process zero-copy in-memory cross-crate optimization store & dependency
//! discovery for `Shomvel/rustc` (`kfrc-server` / `WorkspaceCtxt`).
//!
//! Because `kfrc-server` caches `librustc_codegen_kfrc.dylib` once via `LOAD_MAP` and runs
//! all crates in a Cargo build or `__KFRC_WORKSPACE__` batch inside the same OS process,
//! upstream `rlib` crates publish immutable `Arc<InMemCrateUnit>` snapshots directly into
//! process RAM with zero disk I/O and zero wire serialization.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_cfg::cross_crate::{CrossCrateBinding, InMemCrateUnit, RuntimeRoutineSpec};
use kfrc_object::{ObjectFunction, SymbolBinding};
use rustc_codegen_ssa::{CompiledModule, ModuleKind};
use rustc_hir::def_id::LOCAL_CRATE;
use rustc_middle::middle::codegen_fn_attrs::{CodegenFnAttrFlags, CodegenFnAttrs};
use rustc_middle::middle::dependency_format::Linkage as DepLinkage;
use rustc_middle::ty::TyCtxt;
use rustc_session::config::{CrateType, Lto, OutFileName, OutputType};

/// In-memory cross-crate optimization mode (controlled by `KFRC_INMEM_LTO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InMemLtoMode {
    /// Disabled.
    Off,
    /// Upstream `rlib`s publish to RAM; downstream `rlib`/`bin` do read-only Thin-Import.
    Thin,
    /// Upstream `rlib`s publish to RAM; `bin` executes full Whole-Program Fat LTO in RAM.
    Fat,
    /// Active automatically inside `kfrc-server` (`KFRC_SERVER_ACTIVE=1`): Fat for `bin`
    /// (with graceful fallback to Thin on opaque bitcode/dynamic deps) and Thin for `rlib`.
    Auto,
}

impl InMemLtoMode {
    pub(crate) fn for_session(tcx: TyCtxt<'_>) -> Self {
        let cfg = crate::config::get();
        match cfg.inmem_lto.as_deref().map(str::trim) {
            Some("0" | "off" | "OFF" | "false" | "FALSE") => Self::Off,
            Some("thin" | "THIN") => Self::Thin,
            Some("fat" | "FAT") => Self::Fat,
            Some("auto" | "AUTO" | "1" | "true" | "TRUE") => Self::Auto,
            _ => match tcx.sess.lto() {
                Lto::Fat => Self::Fat,
                Lto::Thin => Self::Thin,
                Lto::No | Lto::ThinLocal => {
                    if cfg.in_server {
                        Self::Auto
                    } else {
                        Self::Off
                    }
                }
            },
        }
    }

    pub(crate) fn is_explicit_off() -> bool {
        matches!(
            crate::config::get().inmem_lto.as_deref().map(str::trim),
            Some("0" | "off" | "OFF" | "false" | "FALSE")
        )
    }

    pub(crate) fn is_enabled(self) -> bool {
        self != Self::Off
    }
}

pub(crate) fn lazy_libs_enabled() -> bool {
    crate::config::get().inmem_lazy_libs
}

/// Maximum number of crates retained in the process-global RAM store (FIFO eviction).
const MAX_STORED_CRATES: usize = 512;

#[derive(Default)]
struct StoreInner {
    by_crate_id: HashMap<u64, Arc<InMemCrateUnit>>,
    by_rlib_path: HashMap<PathBuf, Arc<InMemCrateUnit>>,
    order: VecDeque<(u64, Option<PathBuf>)>,
}

/// Process-global thread-safe in-memory cross-crate IR store (zero disk I/O).
pub(crate) struct InMemCrossCrateStore {
    inner: RwLock<StoreInner>,
}

impl InMemCrossCrateStore {
    fn new() -> Self {
        Self {
            inner: RwLock::new(StoreInner::default()),
        }
    }

    /// Publish an immutable `Arc<InMemCrateUnit>` for an upstream `rlib` crate.
    pub(crate) fn publish(&self, unit: Arc<InMemCrateUnit>) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let id = unit.crate_id;
        let path = unit.rlib_path.clone();
        guard.by_crate_id.insert(id, Arc::clone(&unit));
        if let Some(ref p) = path {
            guard.by_rlib_path.insert(p.clone(), Arc::clone(&unit));
        }
        guard.order.push_back((id, path));
        while guard.order.len() > MAX_STORED_CRATES {
            if let Some((old_id, old_path)) = guard.order.pop_front() {
                if guard
                    .by_crate_id
                    .get(&old_id)
                    .is_some_and(|u| u.crate_id == old_id)
                    && old_id != id
                {
                    guard.by_crate_id.remove(&old_id);
                }
                if let Some(p) = old_path
                    && unit.rlib_path.as_ref() != Some(&p)
                {
                    guard.by_rlib_path.remove(&p);
                }
            }
        }
    }

    /// Look up an upstream crate by `(stable_crate_id, rlib_path)`.
    pub(crate) fn lookup(&self, crate_id: u64, rlib_path: Option<&Path>) -> Option<Arc<InMemCrateUnit>> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if let Some(unit) = guard.by_crate_id.get(&crate_id) {
            return Some(Arc::clone(unit));
        }
        if let Some(p) = rlib_path
            && let Some(unit) = guard.by_rlib_path.get(p)
        {
            return Some(Arc::clone(unit));
        }
        None
    }

    #[allow(dead_code)]
    pub(crate) fn len(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .by_crate_id
            .len()
    }
}

pub(crate) fn store() -> &'static InMemCrossCrateStore {
    static STORE: OnceLock<InMemCrossCrateStore> = OnceLock::new();
    STORE.get_or_init(InMemCrossCrateStore::new)
}

/// True iff this symbol has ordinary Rust-only visibility and may be internalized in whole-program
/// Fat LTO (not `#[no_mangle]`, `#[export_name]`, `#[used]`, `#[rustc_std_internal_symbol]`,
/// custom `#[link_section]`, or foreign item).
pub(crate) fn is_rust_private_attrs(fn_attrs: &CodegenFnAttrs) -> bool {
    !fn_attrs.contains_extern_indicator()
        && !fn_attrs.flags.contains(
            CodegenFnAttrFlags::USED_COMPILER
                | CodegenFnAttrFlags::USED_LINKER
                | CodegenFnAttrFlags::FOREIGN_ITEM,
        )
        && fn_attrs.link_section.is_none()
}

/// Cross-crate plan discovered on the main `tcx` thread before launching the async coordinator.
pub(crate) struct InMemCratePlan {
    pub(crate) mode: InMemLtoMode,
    pub(crate) crate_id: u64,
    /// When `Some`, publish an `Arc<InMemCrateUnit>` for this `rlib` into RAM.
    pub(crate) publish_rlib: Option<Option<PathBuf>>,
    /// When `true`, serialize & embed a non-allocated `SHF_EXCLUDE` `.kfrc.ir` ELF section into
    /// the primary `.o` shard of this `.rlib` so downstream standalone `rustc` processes can run
    /// cross-crate Thin-Import or Whole-Program Fat LTO (`-Clto=thin|fat` / `KFRC_INMEM_LTO`).
    pub(crate) embed_rlib_ir: bool,
    /// When `true`, this `rlib` skips native codegen and emits a tiny deferred stub `.o`.
    pub(crate) emit_deferred_stub: bool,
    /// True when this `Executable` crate should run Whole-Program Fat LTO across `inmem_deps`.
    pub(crate) run_fat_lto: bool,
    /// Upstream crates found in process RAM.
    pub(crate) inmem_deps: Vec<Arc<InMemCrateUnit>>,
    /// External undefined symbols referenced by non-sysroot opaque `.rlib` dependencies.
    pub(crate) opaque_pins: HashSet<String>,
    /// Temporary directory / prefix for materializing any deferred stubs if Fat LTO is not used.
    pub(crate) fallback_obj_dir: Option<PathBuf>,
    /// Stage 5 Plan B fail-fast error if a linked `.rlib` carries a stale/evicted deferred stub.
    pub(crate) stale_deferred_error: Option<String>,
}

/// Per-process session nonce embedded in `fat_lazy` deferred stub markers (`program-graph.md` §4 Plan B)
/// so stale stubs from a previous `kfrc-server` process or evicted cache entries fail fast!
pub(crate) fn server_session_nonce() -> u64 {
    static NONCE: OnceLock<u64> = OnceLock::new();
    *NONCE.get_or_init(|| {
        let pid = u64::from(std::process::id());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0u64, |d| d.as_nanos() as u64);
        (pid.wrapping_mul(0x9E37_79B9_7F4A_7C15)) ^ nanos.rotate_left(17) ^ 0x4B46_5243_5632_0005
    })
}

/// Scan an `.rlib` archive for any `__kfrc_inmem_deferred_<crate_id>[_<nonce>]` stub marker.
pub(crate) fn scan_rlib_deferred_marker(rlib_path: &Path) -> Option<(u64, Option<u64>)> {
    let bytes = fs::read(rlib_path).ok()?;
    let prefix = b"__kfrc_inmem_deferred_";
    let pos = bytes
        .windows(prefix.len())
        .position(|w| w == prefix)?;
    let tail = &bytes[pos + prefix.len()..];
    let end = tail
        .iter()
        .position(|&b| !(b.is_ascii_hexdigit() || b == b'_'))
        .unwrap_or(tail.len());
    let text = std::str::from_utf8(&tail[..end]).ok()?;
    if let Some((cid_s, nonce_s)) = text.split_once('_') {
        let cid = u64::from_str_radix(cid_s, 16).ok()?;
        let nonce = u64::from_str_radix(nonce_s, 16).ok()?;
        Some((cid, Some(nonce)))
    } else {
        let cid = u64::from_str_radix(text, 16).ok()?;
        Some((cid, None))
    }
}

impl InMemCratePlan {
    pub(crate) fn disabled(crate_id: u64) -> Self {
        Self {
            mode: InMemLtoMode::Off,
            crate_id,
            publish_rlib: None,
            embed_rlib_ir: false,
            emit_deferred_stub: false,
            run_fat_lto: false,
            inmem_deps: Vec::new(),
            opaque_pins: HashSet::default(),
            fallback_obj_dir: None,
            stale_deferred_error: None,
        }
    }
}

/// Discover upstream in-memory or `.rlib`-embedded crate units and opaque `.rlib` boundary pins.
pub(crate) fn plan_for_crate(tcx: TyCtxt<'_>, optimize: bool) -> InMemCratePlan {
    let crate_id = tcx.stable_crate_id(LOCAL_CRATE).as_u64();
    let mode = InMemLtoMode::for_session(tcx);
    let crate_types = tcx.crate_types();
    let is_exe = crate_types.contains(&CrateType::Executable);
    let is_rlib = crate_types.contains(&CrateType::Rlib) && !is_exe;
    let is_compiler_builtins = tcx.is_compiler_builtins(LOCAL_CRATE);
    let embed_rlib_ir = is_rlib
        && !is_compiler_builtins
        && optimize
        && !InMemLtoMode::is_explicit_off()
        && !crate::config::get().in_server
        && !kfrc_cfg::PassEnv::get().is_disabled("rlib_embed_ir")
        && (tcx.sess.opts.cg.embed_bitcode || mode.is_enabled());
    // L36: Any crate type that links `.rlib` dependencies (`exe`, `cdylib`, `dylib`,
    // `proc-macro`, `staticlib`) MUST materialize deferred stubs even at `-Copt-level=0`!
    let needs_link_deps = is_exe
        || crate_types.iter().any(|ct| {
            matches!(
                ct,
                CrateType::Cdylib | CrateType::Dylib | CrateType::ProcMacro | CrateType::Staticlib
            )
        });
    if !mode.is_enabled() || !optimize {
        // Even at `-O0` or `mode == Off`, check if any linked `.rlib` is a `fat_lazy` deferred stub,
        // and still allow standalone `rlib` crates to embed `.kfrc.ir` when `-Cembed-bitcode=yes`.
        let mut plan = InMemCratePlan::disabled(crate_id);
        plan.embed_rlib_ir = embed_rlib_ir;
        if needs_link_deps {
            let cur_nonce = server_session_nonce();
            let mut seen_ids: HashSet<u64> = HashSet::default();
            for &cnum in tcx.crates(()) {
                let dep_id = tcx.stable_crate_id(cnum).as_u64();
                let src = tcx.used_crate_source(cnum);
                let Some(rlib_path) = src.rlib.as_deref() else {
                    continue;
                };
                if let Some((stub_cid, stub_nonce)) = scan_rlib_deferred_marker(rlib_path) {
                    let nonce_ok = stub_nonce.is_none_or(|n| n == cur_nonce);
                    if nonce_ok
                        && let Some(unit) = store().lookup(dep_id, Some(rlib_path))
                    {
                        if seen_ids.insert(unit.crate_id) {
                            plan.inmem_deps.push(unit);
                        }
                    } else {
                        plan.stale_deferred_error = Some(format!(
                            "kfrc-inmem-lto: stale or evicted fat_lazy deferred stub `{}` (crate_id={stub_cid:016x}, stub_nonce={stub_nonce:?}, session_nonce={cur_nonce:016x}); rebuild upstream rlib",
                            rlib_path.display()
                        ));
                        break;
                    }
                }
            }
            if !plan.inmem_deps.is_empty() {
                plan.fallback_obj_dir = tcx
                    .output_filenames(())
                    .temp_path_for_cgu(
                        OutputType::Object,
                        "kfrc_deferred_probe",
                        tcx.sess.invocation_temp.as_deref(),
                    )
                    .parent()
                    .map(Path::to_path_buf);
            }
        }
        return plan;
    }

    let is_pure_rlib = crate_types == [CrateType::Rlib];

    let publish_rlib = if is_rlib && !is_compiler_builtins {
        let name = tcx.crate_name(LOCAL_CRATE);
        let rlib_path = match rustc_session::output::filename_for_input(
            tcx.sess,
            CrateType::Rlib,
            name,
            tcx.output_filenames(()),
        ) {
            OutFileName::Real(p) => Some(p),
            OutFileName::Stdout => None,
        };
        Some(rlib_path)
    } else {
        None
    };

    let emit_deferred_stub = publish_rlib.is_some()
        && is_pure_rlib
        && matches!(mode, InMemLtoMode::Fat | InMemLtoMode::Auto)
        && lazy_libs_enabled()
        && !tcx.sess.opts.cg.save_temps
        && tcx.sess.opts.output_types.keys().all(|t| {
            matches!(
                t,
                OutputType::Exe | OutputType::Metadata | OutputType::DepInfo
            )
        });

    let want_fat = is_exe
        && crate_types == [CrateType::Executable]
        && matches!(mode, InMemLtoMode::Fat | InMemLtoMode::Auto);

    let sysroot_libs = tcx.sess.opts.sysroot.path().join("lib").join("rustlib");
    let dep_formats = tcx.dependency_formats(());
    let exe_format = if is_exe && tcx.sess.opts.output_types.should_link() {
        dep_formats.get(&CrateType::Executable)
    } else {
        None
    };

    let mut inmem_deps: Vec<Arc<InMemCrateUnit>> = Vec::new();
    let mut seen_ids: HashSet<u64> = HashSet::default();
    let mut opaque_pins: HashSet<String> = HashSet::default();
    let mut can_fat = want_fat;
    let mut stale_deferred_error: Option<String> = None;
    let cur_nonce = server_session_nonce();

    for &cnum in tcx.crates(()) {
        if let Some(list) = exe_format {
            match list.get(cnum) {
                Some(DepLinkage::Static) => {}
                Some(DepLinkage::NotLinked) | None => continue,
                Some(_) => {
                    // Dynamic dependency: cannot safely run closed-world Fat LTO.
                    can_fat = false;
                    continue;
                }
            }
        } else if is_exe {
            let src = tcx.used_crate_source(cnum);
            if src.rlib.is_none() && src.dylib.is_some() {
                can_fat = false;
                continue;
            }
        }

        let dep_id = tcx.stable_crate_id(cnum).as_u64();
        let src = tcx.used_crate_source(cnum);
        let rlib_path = src.rlib.as_deref();

        if let Some(unit) = store().lookup(dep_id, rlib_path) {
            // Plan B: verify stub nonce matches current session when stub marker is present!
            if let Some(rlib) = rlib_path
                && let Some((stub_cid, Some(stub_nonce))) = scan_rlib_deferred_marker(rlib)
                && stub_nonce != cur_nonce
            {
                stale_deferred_error = Some(format!(
                    "kfrc-inmem-lto: stale fat_lazy stub `{}` (crate_id={stub_cid:016x}, stub_nonce={stub_nonce:016x}, session_nonce={cur_nonce:016x}); rebuild upstream rlib",
                    rlib.display()
                ));
                break;
            }
            if seen_ids.insert(unit.crate_id) {
                inmem_deps.push(unit);
            }
            continue;
        }

        // Not in RAM: check if this `.rlib` carries an embedded `.kfrc.ir` ELF section
        // (written by a prior standalone `rustc` invocation for cross-process Thin/Fat LTO).
        if let Some(rlib) = rlib_path
            && !(rlib.starts_with(&sysroot_libs) || tcx.is_compiler_builtins(cnum))
            && let Some(unit) = load_rlib_embedded_unit(rlib, dep_id)
        {
            if seen_ids.insert(unit.crate_id) {
                inmem_deps.push(unit);
            }
            continue;
        }

        // Not in RAM or embedded: if this `.rlib` carries a `fat_lazy` deferred stub marker, fail fast!
        if needs_link_deps
            && let Some(rlib) = rlib_path
            && let Some((stub_cid, stub_nonce)) = scan_rlib_deferred_marker(rlib)
        {
            stale_deferred_error = Some(format!(
                "kfrc-inmem-lto: evicted/cross-process fat_lazy deferred stub `{}` (crate_id={stub_cid:016x}, stub_nonce={stub_nonce:?}, session_nonce={cur_nonce:016x}); rebuild upstream rlib",
                rlib.display()
            ));
            break;
        }

        // Not in RAM: if we want Fat LTO for an Executable, check whether this crate is an
        // opaque non-sysroot `.rlib` whose undefined symbol refs must be pinned as roots.
        if can_fat
            && let Some(rlib) = rlib_path
            && !(rlib.starts_with(&sysroot_libs) || tcx.is_compiler_builtins(cnum))
        {
            match scan_opaque_rlib_refs(rlib) {
                Ok(refs) => {
                    for sym in refs {
                        opaque_pins.insert(sym);
                    }
                }
                Err(()) => {
                    // Unscannable archive (e.g. LLVM bitcode-only): gracefully degrade to Thin!
                    can_fat = false;
                }
            }
        }
    }

    let run_fat_lto = can_fat && !inmem_deps.is_empty();
    // L36: Materialize deferred stubs for ANY linking crate type (`exe`, `cdylib`, `dylib`,
    // `proc-macro`, `staticlib`) whenever Fat LTO is not absorbing them!
    let fallback_obj_dir = if needs_link_deps && !run_fat_lto {
        tcx.output_filenames(())
            .temp_path_for_cgu(
                OutputType::Object,
                "kfrc_deferred_probe",
                tcx.sess.invocation_temp.as_deref(),
            )
            .parent()
            .map(Path::to_path_buf)
    } else {
        None
    };

    InMemCratePlan {
        mode,
        crate_id,
        publish_rlib,
        embed_rlib_ir,
        emit_deferred_stub,
        run_fat_lto,
        inmem_deps,
        opaque_pins,
        fallback_obj_dir,
        stale_deferred_error,
    }
}

pub(crate) fn to_cross_binding(b: SymbolBinding) -> CrossCrateBinding {
    match b {
        SymbolBinding::Local => CrossCrateBinding::Local,
        SymbolBinding::Weak { hidden } => CrossCrateBinding::Weak { hidden },
        SymbolBinding::Global { hidden } => CrossCrateBinding::Global { hidden },
    }
}

pub(crate) fn from_cross_binding(b: CrossCrateBinding) -> SymbolBinding {
    match b {
        CrossCrateBinding::Local => SymbolBinding::Local,
        CrossCrateBinding::Weak { hidden } => SymbolBinding::Weak { hidden },
        CrossCrateBinding::Global { hidden } => SymbolBinding::Global { hidden },
    }
}

/// Emit a minimal 1-symbol stub object for a deferred `rlib` (`KFRC_INMEM_LAZY_LIBS=1`).
pub(crate) fn emit_deferred_stub_object(
    crate_id: u64,
    shard_name: String,
    shard_path: PathBuf,
) -> Result<CompiledModule, String> {
    let nonce = server_session_nonce();
    let stub_sym = format!("__kfrc_inmem_deferred_{crate_id:016x}_{nonce:016x}");
    let stub_fn = ObjectFunction {
        function: kfrc_body::EncodedFunction {
            symbol: stub_sym,
            bytes: vec![0xC3], // ret
            align: 1,
            relocations: Vec::new(),
            section_tier: kfrc_body::CodeSectionTier::Cold,
        },
        binding: SymbolBinding::Weak { hidden: true },
    };
    let bytes = kfrc_object::write_object_with_data(&[stub_fn], &[])
        .map_err(|e| format!("kfrc-inmem-lto: stub object write failed: {e}"))?;
    fs::write(&shard_path, bytes)
        .map_err(|e| format!("kfrc-inmem-lto: writing stub {}: {e}", shard_path.display()))?;
    Ok(CompiledModule {
        name: shard_name,
        kind: ModuleKind::Regular,
        object: Some(shard_path),
        dwarf_object: None,
        bytecode: None,
        assembly: None,
        llvm_ir: None,
        links_from_incr_cache: Vec::new(),
    })
}

/// Materialize native ELF object for a deferred in-memory dependency when linking without Fat LTO.
pub(crate) fn materialize_deferred_unit(
    unit: &InMemCrateUnit,
    out_dir: &Path,
    exec: &impl kfrc_cfg::pipeline::ParExecutor,
) -> Result<CompiledModule, String> {
    let work_symbols: Vec<String> = unit
        .fn_bindings
        .iter()
        .filter(|(s, _)| unit.s_irs.contains_key(s))
        .map(|(s, _)| s.clone())
        .collect();
    let mut root_symbols = BTreeSet::new();
    for (sym, bind) in &unit.fn_bindings {
        if *bind != CrossCrateBinding::Local && !unit.discardable_symbols.contains(sym) {
            root_symbols.insert(sym.clone());
        }
    }
    for (sym, obj) in &unit.all_data {
        if obj.binding != kfrc_body::DataBinding::Local {
            root_symbols.insert(sym.clone());
        }
    }
    for sym in &unit.asm_symbols {
        root_symbols.insert(sym.clone());
    }
    let mut data_reloc_targets: HashMap<String, Vec<String>> = HashMap::default();
    for (sym, obj) in &unit.all_data {
        if !obj.relocations.is_empty() {
            data_reloc_targets.insert(
                sym.clone(),
                obj.relocations.iter().map(|r| r.target.clone()).collect(),
            );
        }
    }

    let pipeline_out = kfrc_cfg::pipeline::run_crate_pipeline(
        kfrc_cfg::pipeline::CratePipelineInput {
            s_irs: unit.s_irs.clone(),
            summaries: unit.summaries.clone(),
            work_symbols,
            internal_symbols: unit.internal_symbols.clone(),
            address_taken: unit.address_taken.clone(),
            no_inline_symbols: unit.no_inline_symbols.clone(),
            always_inline_symbols: unit.always_inline_symbols.clone(),
            hint_inline_symbols: unit.hint_inline_symbols.clone(),
            target_feature_masks: unit.target_feature_masks.clone(),
            root_symbols,
            adapter_targets: HashSet::default(),
            data_reloc_targets,
            import_only_symbols: HashSet::default(),
            freeze_private_statics: HashSet::default(),
            freeze_pinned_statics: HashSet::default(),
            lazy_cold_only_symbols: HashSet::default(),
            cha_table: kfrc_cfg::ClosedChaTable::default(),
            optimize: true,
            inline: true,
            pre_opt: true,
            enable_merge_functions: true,
        },
        Some(&mut unit.all_data.clone()),
        exec,
    )?;

    let mut encoded_map = pipeline_out.encoded_map;
    let mut all_fns: Vec<(String, SymbolBinding)> = unit
        .fn_bindings
        .iter()
        .map(|(s, b)| (s.clone(), from_cross_binding(*b)))
        .collect();
    for helper_sym in pipeline_out.merged_helpers {
        all_fns.push((helper_sym, SymbolBinding::Global { hidden: true }));
    }

    // Materialize referenced crate-private runtime helpers.
    let mut all_refs: HashSet<String> = HashSet::default();
    for enc in encoded_map.values() {
        for target in enc.references() {
            all_refs.insert(target.to_owned());
        }
    }
    for (sym, spec) in &unit.runtime_specs {
        if all_refs.contains(sym) && !encoded_map.contains_key(sym) {
            let func = lower_runtime_routine(sym, *spec)?;
            encoded_map.insert(sym.clone(), func);
            all_fns.push((sym.clone(), SymbolBinding::Local));
        }
    }

    let mut surviving_fns = Vec::with_capacity(encoded_map.len());
    for (sym, binding) in all_fns {
        if let Some(function) = encoded_map.remove(&sym) {
            surviving_fns.push(ObjectFunction { function, binding });
        }
    }
    let mut all_data = unit.all_data.clone();
    let mut data_order = unit.data_order.clone();
    for obj in pipeline_out.merged_data_objects {
        if !all_data.contains_key(&obj.symbol) {
            data_order.push(obj.symbol.clone());
            all_data.insert(obj.symbol.clone(), obj);
        }
    }
    let mut surviving_fns = surviving_fns;
    let mut surviving_data: Vec<_> = data_order
        .into_iter()
        .filter_map(|s| all_data.remove(&s))
        .collect();

    let name = format!("kfrc_deferred_{}_{:016x}", unit.crate_name, unit.crate_id);
    let path = out_dir.join(format!("{name}.rcgu.o"));
    let needs_cpu_caps = surviving_fns.iter().any(|f| {
        f.function
            .relocations
            .iter()
            .any(|r| r.target == kfrc_cfg::codegen::runtime::CPU_CAPS_SYMBOL)
    });
    let bytes = if needs_cpu_caps
        && !surviving_data
            .iter()
            .any(|d| d.symbol == kfrc_cfg::codegen::runtime::CPU_CAPS_SYMBOL)
    {
        let (init_fn, caps_data) = kfrc_cfg::codegen::runtime::emit_cpu_caps_runtime_shim();
        surviving_fns.push(ObjectFunction {
            function: init_fn,
            binding: SymbolBinding::Weak { hidden: true },
        });
        surviving_data.push(caps_data);
        let empty_weak = kfrc_body::fx_hash::HashSet::default();
        kfrc_object::write_object_with_init_array(
            &surviving_fns,
            &surviving_data,
            &empty_weak,
            &[kfrc_cfg::codegen::runtime::CPU_CAPS_INIT_SYMBOL],
        )
    } else {
        kfrc_object::write_object_with_data(&surviving_fns, &surviving_data)
    }
    .map_err(|e| format!("kfrc-inmem-lto: materializing {}: {e}", unit.crate_name))?;
    fs::write(&path, bytes)
        .map_err(|e| format!("kfrc-inmem-lto: writing {}: {e}", path.display()))?;
    Ok(CompiledModule {
        name,
        kind: ModuleKind::Regular,
        object: Some(path),
        dwarf_object: None,
        bytecode: None,
        assembly: None,
        llvm_ir: None,
        links_from_incr_cache: Vec::new(),
    })
}

pub(crate) fn lower_runtime_routine(
    sym: &str,
    spec: RuntimeRoutineSpec,
) -> Result<kfrc_body::EncodedFunction, String> {
    match spec {
        RuntimeRoutineSpec::Atomic(op, bits, signed) => {
            kfrc_cfg::runtime::lower_atomic_runtime(sym, op, bits, signed)
                .map_err(|e| format!("kfrc-cfg: atomic runtime {sym}: {e}"))
        }
        RuntimeRoutineSpec::Volatile(op, bits, signed) => {
            kfrc_cfg::runtime::lower_volatile_runtime(sym, op, bits, signed)
                .map_err(|e| format!("kfrc-cfg: volatile runtime {sym}: {e}"))
        }
        RuntimeRoutineSpec::VolatileCopy => Ok(kfrc_cfg::runtime::lower_volatile_copy(sym)),
        RuntimeRoutineSpec::Clmul => Ok(kfrc_cfg::runtime::lower_clmul_u64(sym)),
    }
}

/// Scan an `.rlib` `ar` archive for any ELF64 object member carrying an embedded `.kfrc.ir`
/// section, decode its [`InMemCrateUnit`], verify `crate_id`, and cache it in the process store.
pub(crate) fn load_rlib_embedded_unit(
    rlib: &Path,
    expected_crate_id: u64,
) -> Option<Arc<InMemCrateUnit>> {
    let bytes = fs::read(rlib).ok()?;
    let payload = extract_kfrc_ir_from_archive(&bytes)?;
    let unit = kfrc_cfg::cross_crate_codec::decode_crate_unit(&payload, Some(rlib.to_path_buf()))
        .ok()?;
    if unit.crate_id != expected_crate_id {
        return None;
    }
    let arc = Arc::new(unit);
    store().publish(Arc::clone(&arc));
    Some(arc)
}

fn extract_kfrc_ir_from_archive(bytes: &[u8]) -> Option<Vec<u8>> {
    const AR_MAGIC: &[u8] = b"!<arch>\n";
    if bytes.len() < AR_MAGIC.len() || &bytes[..AR_MAGIC.len()] != AR_MAGIC {
        return None;
    }
    let mut pos = AR_MAGIC.len();
    while pos + 60 <= bytes.len() {
        let hdr = &bytes[pos..pos + 60];
        if &hdr[58..60] != b"`\n" {
            return None;
        }
        let size_str = std::str::from_utf8(&hdr[48..58]).ok()?.trim();
        let size: usize = size_str.parse().ok()?;
        let data_start = pos + 60;
        let data_end = data_start.checked_add(size)?;
        if data_end > bytes.len() {
            return None;
        }
        let member = &bytes[data_start..data_end];
        pos = data_end + (size & 1);
        if member.starts_with(b"\x7fELF")
            && let Some(ir) = kfrc_object::extract_kfrc_ir_from_elf(member)
        {
            return Some(ir);
        }
    }
    None
}

/// Pure-Rust (`#![forbid(unsafe_code)]`) `ar` + ELF64 scanner extracting undefined external
/// symbols referenced by an opaque `.rlib` so Whole-Program Fat LTO pins them as roots.
///
/// Returns `Err(())` if the archive cannot be parsed or contains LLVM bitcode members.
pub(crate) fn scan_opaque_rlib_refs(rlib: &Path) -> Result<Vec<String>, ()> {
    let bytes = fs::read(rlib).map_err(|_| ())?;
    scan_opaque_archive_bytes(&bytes)
}

fn scan_opaque_archive_bytes(bytes: &[u8]) -> Result<Vec<String>, ()> {
    const AR_MAGIC: &[u8] = b"!<arch>\n";
    if bytes.len() < AR_MAGIC.len() || &bytes[..AR_MAGIC.len()] != AR_MAGIC {
        return Err(());
    }
    let mut pos = AR_MAGIC.len();
    let mut ext_names: &[u8] = &[];
    let mut undefs: Vec<String> = Vec::new();
    let mut saw_elf_member = false;

    while pos + 60 <= bytes.len() {
        let hdr = &bytes[pos..pos + 60];
        if &hdr[58..60] != b"`\n" {
            return Err(());
        }
        let raw_name = std::str::from_utf8(&hdr[0..16]).map_err(|_| ())?.trim_end();
        let size_str = std::str::from_utf8(&hdr[48..58]).map_err(|_| ())?.trim();
        let size: usize = size_str.parse().map_err(|_| ())?;
        let data_start = pos + 60;
        let data_end = data_start.checked_add(size).ok_or(())?;
        if data_end > bytes.len() {
            return Err(());
        }
        let member = &bytes[data_start..data_end];
        pos = data_end + (size & 1);

        if raw_name == "/" || raw_name == "/SYM64/" {
            continue;
        }
        if raw_name == "//" {
            ext_names = member;
            continue;
        }
        let name = if let Some(off_str) = raw_name.strip_prefix('/') {
            let off: usize = off_str.trim().parse().unwrap_or(usize::MAX);
            if off < ext_names.len() {
                let tail = &ext_names[off..];
                let end = tail
                    .iter()
                    .position(|&b| b == b'/' || b == b'\n')
                    .unwrap_or(tail.len());
                std::str::from_utf8(&tail[..end]).unwrap_or("")
            } else {
                ""
            }
        } else {
            raw_name.trim_end_matches('/')
        };

        if name == "lib.rmeta" || name.ends_with(".rmeta") {
            continue;
        }
        // Reject LLVM bitcode-only archives (`BC\xc0\xde`).
        if member.starts_with(b"BC\xc0\xde") {
            return Err(());
        }
        if member.starts_with(b"\x7fELF") {
            saw_elf_member = true;
            scan_elf64_undef_syms(member, &mut undefs)?;
        }
    }

    if !saw_elf_member {
        // Pure metadata-only / empty rlib has no external symbol references.
        return Ok(Vec::new());
    }
    undefs.sort_unstable();
    undefs.dedup();
    Ok(undefs)
}

fn read_u16_le(b: &[u8], off: usize) -> Result<u16, ()> {
    let s: [u8; 2] = b.get(off..off + 2).ok_or(())?.try_into().map_err(|_| ())?;
    Ok(u16::from_le_bytes(s))
}

fn read_u32_le(b: &[u8], off: usize) -> Result<u32, ()> {
    let s: [u8; 4] = b.get(off..off + 4).ok_or(())?.try_into().map_err(|_| ())?;
    Ok(u32::from_le_bytes(s))
}

fn read_u64_le(b: &[u8], off: usize) -> Result<u64, ()> {
    let s: [u8; 8] = b.get(off..off + 8).ok_or(())?.try_into().map_err(|_| ())?;
    Ok(u64::from_le_bytes(s))
}

/// Extract all `SHN_UNDEF` global/weak symbols from a little-endian ELF64 relocatable object.
fn scan_elf64_undef_syms(elf: &[u8], out: &mut Vec<String>) -> Result<(), ()> {
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" || elf[4] != 2 || elf[5] != 1 {
        return Err(());
    }
    let e_shoff = usize::try_from(read_u64_le(elf, 40)?).map_err(|_| ())?;
    let e_shentsize = usize::from(read_u16_le(elf, 58)?);
    let e_shnum = usize::from(read_u16_le(elf, 60)?);
    if e_shoff == 0 || e_shnum == 0 || e_shentsize < 64 {
        return Ok(());
    }
    let sh_table_end = e_shoff
        .checked_add(e_shnum.checked_mul(e_shentsize).ok_or(())?)
        .ok_or(())?;
    if sh_table_end > elf.len() {
        return Err(());
    }

    const SHT_SYMTAB: u32 = 2;
    const SHN_UNDEF: u16 = 0;
    const STB_GLOBAL: u8 = 1;
    const STB_WEAK: u8 = 2;

    for si in 0..e_shnum {
        let sh = e_shoff + si * e_shentsize;
        let sh_type = read_u32_le(elf, sh + 4)?;
        if sh_type != SHT_SYMTAB {
            continue;
        }
        let sym_off = usize::try_from(read_u64_le(elf, sh + 24)?).map_err(|_| ())?;
        let sym_size = usize::try_from(read_u64_le(elf, sh + 32)?).map_err(|_| ())?;
        let str_sh_idx = usize::try_from(read_u32_le(elf, sh + 40)?).map_err(|_| ())?;
        let ent_size = usize::try_from(read_u64_le(elf, sh + 56)?).map_err(|_| ())?;
        if ent_size < 24 || str_sh_idx >= e_shnum {
            return Err(());
        }
        let str_sh = e_shoff + str_sh_idx * e_shentsize;
        let str_off = usize::try_from(read_u64_le(elf, str_sh + 24)?).map_err(|_| ())?;
        let str_size = usize::try_from(read_u64_le(elf, str_sh + 32)?).map_err(|_| ())?;
        let strtab = elf.get(str_off..str_off.checked_add(str_size).ok_or(())?).ok_or(())?;
        let symtab = elf.get(sym_off..sym_off.checked_add(sym_size).ok_or(())?).ok_or(())?;

        let count = sym_size / ent_size;
        for i in 1..count {
            let entry = i * ent_size;
            let st_name = usize::try_from(read_u32_le(symtab, entry)?).map_err(|_| ())?;
            let st_info = *symtab.get(entry + 4).ok_or(())?;
            let st_shndx = read_u16_le(symtab, entry + 6)?;
            let bind = st_info >> 4;
            if st_shndx == SHN_UNDEF && matches!(bind, STB_GLOBAL | STB_WEAK) && st_name < strtab.len()
            {
                let tail = &strtab[st_name..];
                let nul = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
                if let Ok(name) = std::str::from_utf8(&tail[..nul])
                    && !name.is_empty()
                {
                    out.push(name.to_owned());
                }
            }
        }
    }
    Ok(())
}
