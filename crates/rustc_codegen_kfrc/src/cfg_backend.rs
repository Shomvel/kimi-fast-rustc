//! Opt-in `KFRC_BACKEND=cfg` pipeline driving `kfrc-cfg` directly from rustc MIR.
//!
//! Bypasses Sea-of-Nodes (`kfrc-son`) and Cranelift (`kfrc-cranelift`) completely:
//! `rustc MIR -> kfrc_body::Body -> parallel kfrc-cfg (flat RPO CFG-SSA + fused opt + direct x86-64)
//!   -> live-relocation dead internal function pruning -> kfrc-object (ELF)`.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::Arc;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_cfg::build::build_function;
use kfrc_cfg::opt::OptConfig;
use kfrc_cfg::opt::forward::MapCalleeProvider;
use kfrc_cfg::summary::FunctionSummary;
use kfrc_object::{ObjectFunction, SymbolBinding};
use rustc_codegen_ssa::{CompiledModule, CrateInfo, ModuleKind};
use rustc_middle::mir::mono::{MonoItem, Visibility};
use rustc_middle::ty::{Instance, TyCtxt};
use rustc_session::config::{CrateType, OutputType};

use crate::{
    OngoingCodegen, allocator, config, constants, convert, merge_data_objects, parallel, profile,
    shell_entry,
};

pub(crate) fn codegen_crate_cfg<'tcx>(tcx: TyCtxt<'tcx>) -> Box<dyn Any> {
    let cfg = config::get();
    let t_start = cfg.phase_timings.then(std::time::Instant::now);
    let max_threads = parallel::thread_limit()
        .unwrap_or_else(|error| tcx.dcx().fatal(error))
        .min(16);
    let crate_name = tcx.crate_name(rustc_hir::def_id::LOCAL_CRATE);
    let measurement = profile::start_total(crate_name.as_str());
    let outputs = tcx.output_filenames(());
    let invocation_temp = tcx.sess.invocation_temp.as_deref();
    let entry_plan =
        rustc_middle::ty::print::with_no_trimmed_paths!(shell_entry::UnitEntryPlan::new(tcx));
    let entry_symbol = tcx
        .entry_fn(())
        .map(|(entry, _)| tcx.symbol_name(Instance::mono(tcx, entry)).name.to_string());
    let partition = tcx.collect_and_partition_mono_items(());
    let t_collect = cfg.phase_timings.then(std::time::Instant::now);

    // Adaptive thread count: avoid spawning 12–16 threads for tiny crates (<= 8 functions)!
    let fn_count_est: usize = partition
        .codegen_units
        .iter()
        .map(|cgu| cgu.items().len())
        .sum();
    let threads = fn_count_est.div_ceil(8).clamp(1, max_threads);
    let pool = parallel::WorkPool::new(threads);

    // Build exact compiler-synthesized atomic symbol table BEFORE streaming extraction so
    // background workers can immediately build + pre_opt_fast every extracted Body!
    let mut exact_atomic_symbols: HashMap<String, kfrc_cfg::ir::AtomicCallKind> =
        HashMap::default();
    exact_atomic_symbols.insert(
        crate::atomic::symbol(tcx, kfrc_cranelift::AtomicOperation::Fence, 64, false),
        kfrc_cfg::ir::AtomicCallKind::Fence,
    );
    for (bits, bytes) in [(8u8, 1u8), (16, 2), (32, 4), (64, 8)] {
        for signed in [false, true] {
            exact_atomic_symbols.insert(
                crate::atomic::symbol(tcx, kfrc_cranelift::AtomicOperation::Load, bits, signed),
                kfrc_cfg::ir::AtomicCallKind::Load { bytes, signed },
            );
        }
    }
    let shared_atomic_symbols = Arc::new(exact_atomic_symbols);

    // Start streaming `build + pre_opt_fast + FunctionSummary::compute` on worker threads
    // while the main thread extracts MIR bodies sequentially!
    let pre_opt = cfg.optimize;
    let mut build_stream = pool.start_stream({
        let atomic_syms = shared_atomic_symbols.clone();
        move |(body, dod_hints): (kfrc_body::Body, crate::dod_bridge::DodFunctionHints)| {
            let sym = body.symbol.clone();
            let mut func = build_function(&body).map_err(|e| format!("{sym}: {e}"))?;
            crate::dod_bridge::apply_dod_hints(&mut func, &dod_hints);
            for callee in &mut func.callees {
                if let Some(&kind) = atomic_syms.get(&callee.symbol) {
                    callee.atomic_kind = Some(kind);
                }
            }
            let func = if pre_opt {
                kfrc_cfg::opt::optimize_function(
                    func,
                    &kfrc_cfg::opt::forward::NoCallees,
                    OptConfig::pre_opt_fast(),
                )
                .0
            } else {
                func
            };
            let sum = FunctionSummary::compute(&func);
            Ok::<_, String>((sym, func, sum))
        }
    });

    let extract_cache = std::rc::Rc::new(std::cell::RefCell::new(
        convert::ExtractCache::default(),
    ));
    let mut seen_symbols: HashSet<String> = HashSet::default();
    let mut internal_symbols = HashSet::default();
    let mut no_inline_symbols = HashSet::default();
    let mut always_inline_symbols = HashSet::default();
    let mut hint_inline_symbols = HashSet::default();
    let mut target_feature_masks: HashMap<String, u32> = HashMap::default();
    let mut root_symbols = BTreeSet::new();
    if let Some(entry) = &entry_symbol {
        root_symbols.insert(entry.clone());
    }
    let mut adapters = BTreeMap::new();
    let mut cgu_plans = Vec::with_capacity(partition.codegen_units.len());
    let mut all_data: HashMap<String, kfrc_body::DataObject> = HashMap::default();

    for cgu in partition.codegen_units {
        let mut data_objects: Vec<kfrc_body::DataObject> = Vec::new();
        let mut cgu_data_seen: HashMap<String, usize> = HashMap::default();
        let mut cgu_fns = BTreeMap::new();
        for (item, data) in cgu.items_in_deterministic_order(tcx) {
            match item {
                MonoItem::Fn(instance) => {
                    let symbol = tcx.symbol_name(instance).name.to_string();
                    let binding = match data.linkage {
                        rustc_hir::attrs::Linkage::Internal => {
                            internal_symbols.insert(symbol.clone());
                            SymbolBinding::Local
                        }
                        rustc_hir::attrs::Linkage::LinkOnceODR
                        | rustc_hir::attrs::Linkage::WeakODR
                        | rustc_hir::attrs::Linkage::LinkOnceAny
                        | rustc_hir::attrs::Linkage::WeakAny => {
                            root_symbols.insert(symbol.clone());
                            SymbolBinding::Weak {
                                hidden: data.visibility == Visibility::Hidden,
                            }
                        }
                        _ => {
                            root_symbols.insert(symbol.clone());
                            SymbolBinding::Global {
                                hidden: data.visibility == Visibility::Hidden,
                            }
                        }
                    };
                    cgu_fns.insert(symbol.clone(), binding);

                    if seen_symbols.insert(symbol.clone()) {
                        if let Some(adapter) = entry_plan.as_ref().and_then(|plan| {
                            rustc_middle::ty::print::with_no_trimmed_paths!(
                                plan.compile(tcx, instance)
                            )
                        }) {
                            root_symbols.insert(symbol.clone());
                            adapters.insert(symbol, adapter);
                        } else {
                            let fn_attrs = tcx.codegen_fn_attrs(instance.def_id());
                            if !fn_attrs.target_features.is_empty() {
                                let mut mask = 0u32;
                                for tf in &fn_attrs.target_features {
                                    mask |= match tf.name.as_str() {
                                        "sse2" => 1 << 0,
                                        "sse3" => 1 << 1,
                                        "ssse3" => 1 << 2,
                                        "sse4.1" => 1 << 3,
                                        "sse4.2" => 1 << 4,
                                        "avx" => 1 << 5,
                                        "avx2" => 1 << 6,
                                        "avx512f" => 1 << 7,
                                        "avx512bw" => 1 << 8,
                                        "avx512vl" => 1 << 9,
                                        "pclmulqdq" => 1 << 10,
                                        "vpclmulqdq" => 1 << 11,
                                        "bmi1" => 1 << 12,
                                        "bmi2" => 1 << 13,
                                        "popcnt" => 1 << 14,
                                        "lzcnt" => 1 << 15,
                                        "fma" => 1 << 16,
                                        "aes" => 1 << 17,
                                        "sha" => 1 << 18,
                                        _ => 1 << 31,
                                    };
                                }
                                if mask != 0 {
                                    target_feature_masks.insert(symbol.clone(), mask);
                                }
                            }
                            let is_cold_fn = fn_attrs
                                .flags
                                .contains(rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrFlags::COLD);
                            if fn_attrs.inline == rustc_hir::attrs::InlineAttr::Never || is_cold_fn
                            {
                                no_inline_symbols.insert(symbol.clone());
                            } else if fn_attrs.inline == rustc_hir::attrs::InlineAttr::Always {
                                always_inline_symbols.insert(symbol.clone());
                            } else if fn_attrs.inline == rustc_hir::attrs::InlineAttr::Hint {
                                hint_inline_symbols.insert(symbol.clone());
                            }
                            let body = rustc_middle::ty::print::with_no_trimmed_paths!(
                                convert::convert_instance_with_cache(
                                    tcx,
                                    &extract_cache,
                                    instance,
                                    symbol.clone(),
                                    is_cold_fn,
                                )
                            )
                            .unwrap_or_else(|error| {
                                tcx.dcx().fatal(format!(
                                    "kfrc-cfg: MIR conversion failed for `{symbol}`: {error}"
                                ))
                            });
                            if cfg.dump_body {
                                eprintln!("{body}");
                            }
                            for obj in &body.data_objects {
                                all_data
                                    .entry(obj.symbol.clone())
                                    .or_insert_with(|| obj.clone());
                                if !cgu_data_seen.contains_key(&obj.symbol) {
                                    let idx = data_objects.len();
                                    cgu_data_seen.insert(obj.symbol.clone(), idx);
                                    data_objects.push(obj.clone());
                                }
                            }
                            let dod_hints = crate::dod_bridge::extract_dod_hints(
                                tcx,
                                instance.def_id(),
                                &symbol,
                            );
                            if dod_hints.is_cold_preserve_most {
                                no_inline_symbols.insert(symbol.clone());
                            }
                            build_stream.push((body, dod_hints));
                        }
                    }
                }
                MonoItem::Static(def_id) => {
                    let symbol = tcx.symbol_name(Instance::mono(tcx, def_id)).name;
                    let binding = match (data.linkage, data.visibility) {
                        (rustc_hir::attrs::Linkage::Internal, _) => kfrc_body::DataBinding::Local,
                        (
                            rustc_hir::attrs::Linkage::LinkOnceODR
                            | rustc_hir::attrs::Linkage::WeakODR
                            | rustc_hir::attrs::Linkage::LinkOnceAny
                            | rustc_hir::attrs::Linkage::WeakAny,
                            vis,
                        ) => kfrc_body::DataBinding::Weak {
                            hidden: vis == Visibility::Hidden,
                        },
                        (rustc_hir::attrs::Linkage::External, Visibility::Hidden) => {
                            kfrc_body::DataBinding::Global { hidden: true }
                        }
                        (rustc_hir::attrs::Linkage::External, Visibility::Default) => {
                            kfrc_body::DataBinding::Global { hidden: false }
                        }
                        (linkage, visibility) => tcx.dcx().fatal(format!(
                            "kfrc-cfg: static `{}` has unsupported linkage {linkage:?} / {visibility:?}",
                            tcx.def_path_str(def_id)
                        )),
                    };
                    let mut builder = kfrc_body::BodyBuilder::new(
                        symbol,
                        kfrc_body::FunctionAbi {
                            args: Vec::new(),
                            ret: kfrc_body::PassMode::Ignore,
                            c_variadic: false,
                        },
                        kfrc_body::RecordedTypes::new(),
                    );
                    constants::ConstantCx::new(tcx, symbol)
                        .static_data(def_id, binding, &mut builder)
                        .unwrap_or_else(|error| {
                            tcx.dcx().fatal(format!("kfrc-cfg: static data: {error}"))
                        });
                    let objs = builder.finish().data_objects;
                    for obj in &objs {
                        if !obj.unnamed_address || obj.binding != kfrc_body::DataBinding::Local {
                            for reloc in &obj.relocations {
                                root_symbols.insert(reloc.target.clone());
                            }
                        }
                        all_data
                            .entry(obj.symbol.clone())
                            .or_insert_with(|| obj.clone());
                        if !cgu_data_seen.contains_key(&obj.symbol) {
                            let idx = data_objects.len();
                            cgu_data_seen.insert(obj.symbol.clone(), idx);
                            data_objects.push(obj.clone());
                        }
                    }
                }
                MonoItem::GlobalAsm(_) => tcx.dcx().fatal("kfrc-cfg: global_asm! is not supported"),
            }
        }
        cgu_plans.push((cgu.name().to_string(), cgu.is_primary(), cgu_fns, data_objects));
    }
    let t_extract = cfg.phase_timings.then(std::time::Instant::now);

    // Conservatively treat symbols referenced in data relocations as address-taken.
    let mut address_taken = HashSet::default();
    for obj in all_data.values() {
        for reloc in &obj.relocations {
            address_taken.insert(reloc.target.clone());
        }
    }

    // Drain streaming `build + pre_opt_fast + FunctionSummary::compute` results!
    let built = build_stream.finish();
    let mut s_irs: HashMap<String, kfrc_cfg::ir::Function> = HashMap::default();
    let mut summaries: HashMap<String, FunctionSummary> = HashMap::default();
    let mut work_symbols = Vec::with_capacity(built.len());
    for res in built {
        let (sym, func, sum) = res.unwrap_or_else(|e| tcx.dcx().fatal(format!("kfrc-cfg: {e}")));
        work_symbols.push(sym.clone());
        summaries.insert(sym.clone(), sum);
        s_irs.insert(sym, func);
    }
    kfrc_cfg::summary::compute_module_fnattrs(&s_irs, &mut summaries);
    let t_build = cfg.phase_timings.then(std::time::Instant::now);

    // Compute sole-call-site & dual-small crate-internal non-address-taken callees for guaranteed
    // zero-bloat inlining, plus exact reachable per-callee call counts for multi-caller throttling!
    let compute_call_graph_info = |irs: &HashMap<String, kfrc_cfg::ir::Function>,
                                   sums: &HashMap<String, FunctionSummary>,
                                   internals: &HashSet<String>,
                                   addr_taken: &HashSet<String>,
                                   roots: &BTreeSet<String>|
     -> (HashMap<String, String>, HashSet<String>, HashMap<String, usize>) {
        // First find functions reachable in the S-IR call graph from exported roots/data
        // so dead internal functions don't inflate call counts!
        let mut reachable: HashSet<String> = HashSet::default();
        let mut q: Vec<String> = roots.iter().cloned().collect();
        for sym in addr_taken {
            if irs.contains_key(sym) {
                q.push(sym.clone());
            }
        }
        while let Some(sym) = q.pop() {
            if !reachable.insert(sym.clone()) {
                continue;
            }
            if let Some(func) = irs.get(&sym) {
                for block in &func.blocks {
                    for &v in &block.insts {
                        let rec = func.inst(v);
                        if !rec.is_dead() && rec.op == kfrc_cfg::ir::Opcode::Call {
                            let target = &func.callees[rec.aux as usize].symbol;
                            if !reachable.contains(target) {
                                q.push(target.clone());
                            }
                        }
                    }
                }
            }
        }

        let mut call_counts: HashMap<String, (usize, Option<String>)> = HashMap::default();
        for sym in &reachable {
            if let Some(func) = irs.get(sym) {
                for block in &func.blocks {
                    for &v in &block.insts {
                        let rec = func.inst(v);
                        if !rec.is_dead() && rec.op == kfrc_cfg::ir::Opcode::Call {
                            let target = &func.callees[rec.aux as usize].symbol;
                            let entry = call_counts
                                .entry(target.clone())
                                .or_insert_with(|| (0, Some(sym.clone())));
                            entry.0 += 1;
                            if entry.1.as_deref() != Some(sym.as_str()) {
                                entry.1 = None;
                            }
                        }
                    }
                }
            }
        }
        let mut sole = HashMap::default();
        let mut dual_small = HashSet::default();
        let mut total_counts = HashMap::default();
        for (sym, (count, unique_caller)) in call_counts {
            total_counts.insert(sym.clone(), count);
            if internals.contains(&sym) && !addr_taken.contains(&sym) {
                if let Some(caller) = unique_caller
                    && (count == 1
                        || (count == 2
                            && sums.get(&sym).is_some_and(|s| {
                                s.atomic_or_leaf_dispatcher && !s.has_loops && s.hot_insts <= 45
                            })))
                {
                    sole.insert(sym, caller);
                } else if count == 2
                    && sums.get(&sym).is_some_and(|s| {
                        !s.has_loops
                            && !s.is_cold_heavy_slowpath
                            && s.live_insts <= 28
                            && s.block_count <= 6
                    })
                {
                    dual_small.insert(sym);
                }
            }
        }
        (sole, dual_small, total_counts)
    };

    // Protect exported thin wrappers owning a large/loop sole callee from being inlined
    // into callers (shared helper used before and after Phase 1.5).
    let protect_exported_sole_wrappers = |sole_map: &HashMap<String, String>,
                                          sums: &HashMap<String, FunctionSummary>,
                                          internals: &HashSet<String>,
                                          no_inline: &mut HashSet<String>| {
        for (callee_sym, owner_sym) in sole_map {
            if !internals.contains(owner_sym)
                && sums.get(owner_sym).is_some_and(|s| s.live_insts <= 65)
                && sums
                    .get(callee_sym)
                    .is_some_and(|s| s.has_loops || s.live_insts > 40)
            {
                no_inline.insert(owner_sym.clone());
            }
        }
    };

    // Phase 1.5: Levelized Bottom-Up CGSCC Pre-Inlining Waves (parallel across all threads!).
    // Compute Tarjan SCCs on the local call graph so leaf helpers collapse first (wave 1:
    // `NonNull::add`/`ptr::add`, wave 2: `split_at`/`_mm256_movemask_epi8`, wave 3:
    // `ChunksExact::next`/`Range::next`, wave 4: mid-level wrappers), shrinking helper IR and
    // stack slots via CopyBytes-SROA BEFORE being inlined into hot callers in Phase 2!
    if cfg.optimize && cfg.inline {
        let (initial_sole_map, _init_dual, initial_call_counts) = compute_call_graph_info(
            &s_irs,
            &summaries,
            &internal_symbols,
            &address_taken,
            &root_symbols,
        );
        let shared_init_counts = Arc::new(initial_call_counts);
        protect_exported_sole_wrappers(
            &initial_sole_map,
            &summaries,
            &internal_symbols,
            &mut no_inline_symbols,
        );
        let initial_sole: HashSet<String> = initial_sole_map.keys().cloned().collect();

        // Build compact integer call graph & Tarjan SCC bottom-up topological levels.
        let n_fn = work_symbols.len();
        let mut sym_to_id: HashMap<&str, usize> = HashMap::default();
        for (i, s) in work_symbols.iter().enumerate() {
            sym_to_id.insert(s.as_str(), i);
        }
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n_fn];
        for (i, s) in work_symbols.iter().enumerate() {
            if let Some(func) = s_irs.get(s) {
                for c in &func.callees {
                    if c.symbol != *s
                        && let Some(&j) = sym_to_id.get(c.symbol.as_str())
                        && !adj[i].contains(&j)
                    {
                        adj[i].push(j);
                    }
                }
            }
        }
        // Iterative Tarjan SCC algorithm (no recursion overflow on deep call graphs).
        let mut index_counter = 0u32;
        let mut indices = vec![u32::MAX; n_fn];
        let mut lowlink = vec![0u32; n_fn];
        let mut on_stack = vec![false; n_fn];
        let mut tarjan_stack: Vec<usize> = Vec::with_capacity(n_fn);
        let mut scc_of = vec![usize::MAX; n_fn];
        let mut scc_nodes: Vec<Vec<usize>> = Vec::new();
        for start in 0..n_fn {
            if indices[start] != u32::MAX {
                continue;
            }
            let mut dfs_stack: Vec<(usize, usize)> = vec![(start, 0)];
            indices[start] = index_counter;
            lowlink[start] = index_counter;
            index_counter += 1;
            tarjan_stack.push(start);
            on_stack[start] = true;
            while let Some((v, ei)) = dfs_stack.last_mut() {
                let v = *v;
                if *ei < adj[v].len() {
                    let w = adj[v][*ei];
                    *ei += 1;
                    if indices[w] == u32::MAX {
                        indices[w] = index_counter;
                        lowlink[w] = index_counter;
                        index_counter += 1;
                        tarjan_stack.push(w);
                        on_stack[w] = true;
                        dfs_stack.push((w, 0));
                    } else if on_stack[w] {
                        lowlink[v] = lowlink[v].min(indices[w]);
                    }
                } else {
                    if lowlink[v] == indices[v] {
                        let sid = scc_nodes.len();
                        let mut comp = Vec::new();
                        while let Some(w) = tarjan_stack.pop() {
                            on_stack[w] = false;
                            scc_of[w] = sid;
                            comp.push(w);
                            if w == v {
                                break;
                            }
                        }
                        scc_nodes.push(comp);
                    }
                    dfs_stack.pop();
                    if let Some(&(parent, _)) = dfs_stack.last() {
                        lowlink[parent] = lowlink[parent].min(lowlink[v]);
                    }
                }
            }
        }
        // `scc_nodes` is in reverse topological order (callees before callers).

        // Kahn DAG Concurrent Bottom-Up CGSCC (no fixed 3-wave depth limit!):
        // Build condensed SCC DAG (`callee_scc -> caller_scc`, `in_degree`), start from leaf
        // SCCs (`in_degree == 0`), and process each ready topological frontier in parallel until
        // all deep helper chains converge or the linearly-scaled crate prep budget is reached!
        let n_scc = scc_nodes.len();
        let mut scc_callers: Vec<Vec<usize>> = vec![Vec::new(); n_scc];
        let mut scc_in_deg = vec![0usize; n_scc];
        for (sid, comp) in scc_nodes.iter().enumerate() {
            let mut seen_callee_sccs: Vec<usize> = Vec::new();
            for &u in comp {
                for &w in &adj[u] {
                    let wsid = scc_of[w];
                    if wsid != sid && !seen_callee_sccs.contains(&wsid) {
                        seen_callee_sccs.push(wsid);
                        scc_callers[wsid].push(sid);
                        scc_in_deg[sid] += 1;
                    }
                }
            }
        }
        let total_crate_insts: usize = summaries.values().map(|s| s.live_insts as usize).sum();
        let max_prep_work = (total_crate_insts.saturating_mul(4)).max(4000);
        let mut prep_work_used = 0usize;

        let mut ready_sccs: Vec<usize> = (0..n_scc).filter(|&s| scc_in_deg[s] == 0).collect();
        let snap_no_inline = Arc::new(no_inline_symbols.clone());
        let snap_always_inline = Arc::new(always_inline_symbols.clone());
        let snap_hint_inline = Arc::new(hint_inline_symbols.clone());
        let snap_target_features = Arc::new(target_feature_masks.clone());

        while !ready_sccs.is_empty() && prep_work_used < max_prep_work {
            let cur_sccs = std::mem::take(&mut ready_sccs);
            let mut wave: Vec<String> = Vec::new();
            for &sid in &cur_sccs {
                for &u in &scc_nodes[sid] {
                    if adj[u].is_empty() {
                        continue;
                    }
                    let sym = &work_symbols[u];
                    let sum = &summaries[sym];
                    let is_internal = internal_symbols.contains(sym);
                    let eligible = if is_internal {
                        sum.live_insts <= 160
                    } else {
                        always_inline_symbols.contains(sym)
                            && !no_inline_symbols.contains(sym)
                            && !sum.has_loops
                            && sum.live_insts <= 80
                    };
                    if eligible {
                        prep_work_used += sum.live_insts as usize;
                        wave.push(sym.clone());
                    }
                }
            }
            if !wave.is_empty() {
                let wave_small_sole: HashSet<String> = initial_sole
                    .iter()
                    .filter(|s| {
                        summaries
                            .get(*s)
                            .is_some_and(|sum| sum.residual_hot_cost <= 64 && !sum.has_loops)
                    })
                    .cloned()
                    .collect();
                let snap_irs = Arc::new(s_irs);
                let snap_sums = Arc::new(summaries);
                let snap_small_sole = Arc::new(wave_small_sole);
                let pre_inlined = pool.map(wave, {
                    let snap_irs = snap_irs.clone();
                    let snap_sums = snap_sums.clone();
                    let snap_small_sole = snap_small_sole.clone();
                    let snap_no_inline = snap_no_inline.clone();
                    let snap_always_inline = snap_always_inline.clone();
                    let snap_hint_inline = snap_hint_inline.clone();
                    let snap_target_features = snap_target_features.clone();
                    let snap_caller_counts = shared_init_counts.clone();
                    move |sym| {
                        let func = snap_irs[&sym].clone();
                        let has_call = func.callees.iter().any(|c| {
                            c.symbol != func.symbol
                                && !snap_no_inline.contains(&c.symbol)
                                && snap_irs.contains_key(&c.symbol)
                        });
                        if !has_call {
                            return (sym, None);
                        }
                        let provider = MapCalleeProvider {
                            bodies: &snap_irs,
                            summaries: &snap_sums,
                            sole_call_sites: Some(&snap_small_sole),
                            no_inline: Some(&snap_no_inline),
                            always_inline: Some(&snap_always_inline),
                            hint_inline: Some(&snap_hint_inline),
                            target_features: Some(&snap_target_features),
                            caller_counts: Some(&snap_caller_counts),
                        };
                        let (opt_f, _) = kfrc_cfg::opt::optimize_function(
                            func,
                            &provider,
                            OptConfig::pre_inline_fast(),
                        );
                        let new_sum = FunctionSummary::compute(&opt_f);
                        // Allow compact residual growth while preventing multi-hundred-inst
                        // sole-call-site snowballs before Phase 2a.
                        if new_sum.residual_hot_cost > 200 || new_sum.live_insts > 260 {
                            return (sym, None);
                        }
                        (sym, Some((opt_f, new_sum)))
                    }
                });
                s_irs = Arc::try_unwrap(snap_irs).unwrap_or_else(|a| (*a).clone());
                summaries = Arc::try_unwrap(snap_sums).unwrap_or_else(|a| (*a).clone());
                let mut updated_any = false;
                for (sym, updated) in pre_inlined {
                    if let Some((opt_f, new_sum)) = updated {
                        summaries.insert(sym.clone(), new_sum);
                        s_irs.insert(sym, opt_f);
                        updated_any = true;
                    }
                }
                if updated_any {
                    kfrc_cfg::summary::compute_module_fnattrs(&s_irs, &mut summaries);
                }
            }
            for &sid in &cur_sccs {
                for &caller_sid in &scc_callers[sid] {
                    scc_in_deg[caller_sid] -= 1;
                    if scc_in_deg[caller_sid] == 0 {
                        ready_sccs.push(caller_sid);
                    }
                }
            }
        }
    }

    let (sole_caller_map, dual_small_sites, final_caller_counts) = compute_call_graph_info(
        &s_irs,
        &summaries,
        &internal_symbols,
        &address_taken,
        &root_symbols,
    );
    protect_exported_sole_wrappers(
        &sole_caller_map,
        &summaries,
        &internal_symbols,
        &mut no_inline_symbols,
    );
    let mut sole_call_sites: HashSet<String> = sole_caller_map.keys().cloned().collect();
    sole_call_sites.extend(dual_small_sites);

    // 2a. Optimize and layout-lower all functions into L-IR in parallel!
    let shared_irs = Arc::new(s_irs);
    let shared_sums = Arc::new(summaries);
    let shared_internal = Arc::new(internal_symbols.clone());
    let shared_addr = Arc::new(address_taken.clone());
    let shared_sole = Arc::new(sole_call_sites);
    let shared_no_inline = Arc::new(no_inline_symbols);
    let shared_always_inline = Arc::new(always_inline_symbols);
    let shared_hint_inline = Arc::new(hint_inline_symbols);
    let shared_target_features = Arc::new(target_feature_masks);
    let shared_caller_counts = Arc::new(final_caller_counts);
    let opt_cfg = OptConfig {
        optimize: cfg.optimize,
        inline: cfg.inline,
        run_loops: cfg.optimize,
        max_forward_rounds: 4,
    };

    // 2a. Demand-Driven Root-First Phase 2a:
    //     When optimizing, start from `root_symbols ∪ address_taken ∪ adapter refs`, lower in
    //     parallel, then discover any surviving internal callees referenced by the lowered L-IR
    //     until closure — completely skipping the 65%–80% fully-inlined dead internal helpers!
    let mut lowered_map: HashMap<String, kfrc_cfg::ir::Function> = HashMap::default();
    let mut total_inlined = 0u32;
    let mut frontier: Vec<String> = Vec::new();
    let mut queued: HashSet<String> = HashSet::default();
    if cfg.optimize {
        for sym in &root_symbols {
            if shared_irs.contains_key(sym) && queued.insert(sym.clone()) {
                frontier.push(sym.clone());
            }
        }
        for sym in &address_taken {
            if shared_irs.contains_key(sym) && queued.insert(sym.clone()) {
                frontier.push(sym.clone());
            }
        }
        for (enc, objs) in adapters.values() {
            for target in enc.references() {
                if shared_irs.contains_key(target) && queued.insert(target.to_owned()) {
                    frontier.push(target.to_owned());
                }
            }
            for obj in objs {
                for r in &obj.relocations {
                    if shared_irs.contains_key(&r.target) && queued.insert(r.target.clone()) {
                        frontier.push(r.target.clone());
                    }
                }
            }
        }
    } else {
        for sym in &work_symbols {
            if queued.insert(sym.clone()) {
                frontier.push(sym.clone());
            }
        }
    }

    while !frontier.is_empty() {
        let batch = std::mem::take(&mut frontier);
        let lowered_results = pool.map(batch, {
            let shared_irs = shared_irs.clone();
            let shared_sums = shared_sums.clone();
            let shared_internal = shared_internal.clone();
            let shared_addr = shared_addr.clone();
            let shared_sole = shared_sole.clone();
            let shared_no_inline = shared_no_inline.clone();
            let shared_always_inline = shared_always_inline.clone();
            let shared_hint_inline = shared_hint_inline.clone();
            let shared_target_features = shared_target_features.clone();
            let shared_caller_counts = shared_caller_counts.clone();
            move |sym| {
                let provider = MapCalleeProvider {
                    bodies: &shared_irs,
                    summaries: &shared_sums,
                    sole_call_sites: Some(&shared_sole),
                    no_inline: Some(&shared_no_inline),
                    always_inline: Some(&shared_always_inline),
                    hint_inline: Some(&shared_hint_inline),
                    target_features: Some(&shared_target_features),
                    caller_counts: Some(&shared_caller_counts),
                };
                let func = shared_irs[&sym].clone();
                let is_internal = shared_internal.contains(&sym);
                let is_addr_taken = shared_addr.contains(&sym);
                let (lowered, inlined) = kfrc_cfg::optimize_and_lower_prepared_function(
                    func,
                    &provider,
                    &shared_sums,
                    is_internal,
                    is_addr_taken,
                    pre_opt,
                    opt_cfg,
                )
                .map_err(|e| format!("{sym}: {e}"))?;
                Ok::<_, String>((sym, lowered, inlined))
            }
        });

        for res in lowered_results {
            let (sym, lowered, inlined) =
                res.unwrap_or_else(|e| tcx.dcx().fatal(format!("kfrc-cfg: {e}")));
            total_inlined += inlined;
            if cfg.optimize {
                for block in &lowered.blocks {
                    for &v in &block.insts {
                        let rec = lowered.inst(v);
                        if rec.is_dead() {
                            continue;
                        }
                        match rec.op {
                            kfrc_cfg::ir::Opcode::Call => {
                                let target = &lowered.callees[rec.aux as usize].symbol;
                                if shared_irs.contains_key(target) && queued.insert(target.clone())
                                {
                                    frontier.push(target.clone());
                                }
                            }
                            kfrc_cfg::ir::Opcode::SymbolAddr => {
                                if let Some(target) = lowered.symbols.get(rec.aux as usize)
                                    && shared_irs.contains_key(target)
                                    && queued.insert(target.clone())
                                {
                                    frontier.push(target.clone());
                                }
                            }
                            kfrc_cfg::ir::Opcode::Const => {
                                if let Some(kfrc_cfg::ir::ConstData::SymbolAddress {
                                    symbol, ..
                                }) = lowered.consts.get(rec.aux as usize)
                                    && let Some(target) = lowered.symbols.get(symbol.index())
                                    && shared_irs.contains_key(target)
                                    && queued.insert(target.clone())
                                {
                                    frontier.push(target.clone());
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            lowered_map.insert(sym, lowered);
        }
    }

    // 2b. Crate-wide Parameterized Safe Function Merging (MergeFunctions, Issue #24 P1.2)!
    //     Run on live post-opt L-IR functions (reachable from roots/data) so parameterized
    //     duplicates (`word`/`sentence`/`grapheme`/`emoji_category`, `XID_Start`/`XID_Continue`,
    //     etc.) share ONE compiled internal body via 12-17B sibling tail-call thunks!
    let mut shape_dedup = 0usize;
    let mut live_lir_for_encode: Option<HashSet<String>> = None;
    if cfg.optimize && !cgu_plans.is_empty() {
        let mut live_lir: HashSet<String> = HashSet::default();
        let mut q: Vec<String> = root_symbols.iter().cloned().collect();
        for sym in &address_taken {
            if lowered_map.contains_key(sym) {
                q.push(sym.clone());
            }
        }
        while let Some(sym) = q.pop() {
            if !live_lir.insert(sym.clone()) {
                continue;
            }
            if let Some(func) = lowered_map.get(&sym) {
                for block in &func.blocks {
                    for &v in &block.insts {
                        let rec = func.inst(v);
                        if rec.is_dead() {
                            continue;
                        }
                        match rec.op {
                            kfrc_cfg::ir::Opcode::Call => {
                                let target = &func.callees[rec.aux as usize].symbol;
                                if !live_lir.contains(target) {
                                    q.push(target.clone());
                                }
                            }
                            kfrc_cfg::ir::Opcode::SymbolAddr => {
                                if let Some(target) = func.symbols.get(rec.aux as usize)
                                    && !live_lir.contains(target)
                                {
                                    q.push(target.clone());
                                }
                            }
                            kfrc_cfg::ir::Opcode::Const => {
                                if let Some(kfrc_cfg::ir::ConstData::SymbolAddress {
                                    symbol, ..
                                }) = func.consts.get(rec.aux as usize)
                                    && let Some(target) = func.symbols.get(symbol.index())
                                    && !live_lir.contains(target)
                                {
                                    q.push(target.clone());
                                }
                            }
                            _ => {}
                        }
                    }
                }
            } else if let Some((enc, objs)) = adapters.get(&sym) {
                for target in enc.references() {
                    if !live_lir.contains(target) {
                        q.push(target.to_owned());
                    }
                }
                for obj in objs {
                    for r in &obj.relocations {
                        if !live_lir.contains(&r.target) {
                            q.push(r.target.clone());
                        }
                    }
                }
            }
            if let Some(obj) = all_data.get(&sym) {
                for r in &obj.relocations {
                    if !live_lir.contains(&r.target) {
                        q.push(r.target.clone());
                    }
                }
            }
        }
        let live_order: Vec<String> = work_symbols
            .iter()
            .filter(|s| live_lir.contains(*s))
            .cloned()
            .collect();
        let merged_groups =
            kfrc_cfg::summary::merge_parameterized_functions(&lowered_map, &live_order);
        for grp in merged_groups {
            let helper_sym = grp.helper.symbol.clone();
            internal_symbols.insert(helper_sym.clone());
            cgu_plans[0]
                .2
                .insert(helper_sym.clone(), SymbolBinding::Global { hidden: true });
            live_lir.insert(helper_sym.clone());
            work_symbols.push(helper_sym.clone());
            lowered_map.insert(helper_sym, grp.helper);
            shape_dedup += grp.wrappers.len().saturating_sub(1);
            for (wsym, wfn, desc_obj) in grp.wrappers {
                if let Some(obj) = desc_obj {
                    all_data
                        .entry(obj.symbol.clone())
                        .or_insert_with(|| obj.clone());
                    // Attach the local `.rodata` descriptor to the CGU that owns `wsym`!
                    if let Some(plan) = cgu_plans.iter_mut().find(|p| p.2.contains_key(&wsym)) {
                        merge_data_objects(tcx, &mut plan.3, vec![obj]);
                    } else {
                        merge_data_objects(tcx, &mut cgu_plans[0].3, vec![obj]);
                    }
                }
                lowered_map.insert(wsym, wfn);
            }
        }
        live_lir_for_encode = Some(live_lir);
    }

    // 2c. Encode ONLY live L-IR functions directly to x86-64 in parallel (skips dead inlined
    //     internal functions before ISel/RegAlloc/Encode, cutting both compile time and `.text`!).
    let encode_list: Vec<(String, kfrc_cfg::ir::Function)> = work_symbols
        .into_iter()
        .filter(|s| {
            live_lir_for_encode
                .as_ref()
                .is_none_or(|live| live.contains(s))
        })
        .filter_map(|s| lowered_map.remove(&s).map(|f| (s, f)))
        .collect();
    let compiled_results = pool.map(encode_list, |(sym, func)| {
        let encoded = kfrc_cfg::encode_lowered_function(&func);
        (sym, encoded)
    });

    let mut encoded_map: HashMap<String, kfrc_body::EncodedFunction> = HashMap::default();
    let mut icf_canonical: HashMap<u64, String> = HashMap::default();
    let mut global_icf_canonical: HashMap<u64, String> = HashMap::default();
    let mut icf_redirect: HashMap<String, String> = HashMap::default();
    for (sym, encoded) in compiled_results {
        // Safe ICF (Issue #24 P1.5):
        // 1. Internal, non-address-taken functions with identical machine bytes + relocations
        //    redirect callers directly to one canonical body (0B duplicate!).
        // 2. Exported Global functions (INCLUDING address-taken vtable entries!) with identical
        //    machine bytes + relocations become a 5-byte sibling `jmp canonical` thunk —
        //    preserving distinct symbol addresses (`&fn_a != &fn_b`) & exact ABI!
        if cfg.optimize {
            let fp = kfrc_cfg::summary::safe_icf_fingerprint(&encoded);
            if internal_symbols.contains(&sym) {
                if !address_taken.contains(&sym) {
                    if let Some(canon) = icf_canonical.get(&fp)
                        && encoded_map.get(canon).is_some_and(|c| {
                            c.bytes == encoded.bytes && c.relocations == encoded.relocations
                        })
                    {
                        icf_redirect.insert(sym.clone(), canon.clone());
                        shape_dedup += 1;
                        continue;
                    }
                    icf_canonical.insert(fp, sym.clone());
                }
            } else if encoded.bytes.len() > 8 {
                if let Some(canon) = global_icf_canonical.get(&fp)
                    && encoded_map.get(canon).is_some_and(|c| {
                        c.bytes == encoded.bytes && c.relocations == encoded.relocations
                    })
                {
                    let thunk = kfrc_body::EncodedFunction {
                        symbol: sym.clone(),
                        bytes: vec![0xE9, 0x00, 0x00, 0x00, 0x00],
                        align: 16,
                        relocations: vec![kfrc_body::CodeRelocation {
                            offset: 1,
                            target: canon.clone(),
                            addend: -4,
                            kind: kfrc_body::CodeRelocationKind::Call,
                        }],
                    };
                    encoded_map.insert(sym, thunk);
                    shape_dedup += 1;
                    continue;
                }
                global_icf_canonical.insert(fp, sym.clone());
            }
        }
        encoded_map.insert(sym, encoded);
    }
    if !icf_redirect.is_empty() {
        for enc in encoded_map.values_mut() {
            for reloc in &mut enc.relocations {
                if let Some(canon) = icf_redirect.get(&reloc.target) {
                    reloc.target = canon.clone();
                }
            }
        }
    }

    // Register crate-private atomic / volatile / clmul runtime routines referenced by any function.
    if let Some(plan0) = cgu_plans.first_mut() {
        let mut all_refs: HashSet<String> = HashSet::default();
        for enc in encoded_map.values() {
            for target in enc.references() {
                all_refs.insert(target.to_owned());
            }
        }
        for (enc, _) in adapters.values() {
            for target in enc.references() {
                all_refs.insert(target.to_owned());
            }
        }
        for &operation in kfrc_cranelift::AtomicOperation::ALL {
            for bits in [8u8, 16, 32, 64] {
                for signed in [false, true] {
                    if operation == kfrc_cranelift::AtomicOperation::Fence
                        && (bits != 64 || signed)
                    {
                        continue;
                    }
                    let sym = crate::atomic::symbol(tcx, operation, bits, signed);
                    if all_refs.contains(&sym)
                        && !encoded_map.contains_key(&sym)
                        && !adapters.contains_key(&sym)
                    {
                        let func = crate::machine::atomic_runtime(&sym, operation, bits, signed)
                            .unwrap_or_else(|e| {
                                tcx.dcx()
                                    .fatal(format!("kfrc-cfg: atomic runtime {sym}: {e}"))
                            });
                        encoded_map.insert(sym.clone(), func);
                        internal_symbols.insert(sym.clone());
                        plan0.2.insert(sym, SymbolBinding::Local);
                    }
                }
            }
        }
        for &operation in kfrc_cranelift::VolatileOperation::ALL {
            for bits in [8u8, 16, 32, 64] {
                for signed in [false, true] {
                    let sym = crate::volatile::symbol(tcx, operation, bits, signed);
                    if all_refs.contains(&sym)
                        && !encoded_map.contains_key(&sym)
                        && !adapters.contains_key(&sym)
                    {
                        let func = crate::machine::volatile_runtime(&sym, operation, bits, signed)
                            .unwrap_or_else(|e| {
                                tcx.dcx()
                                    .fatal(format!("kfrc-cfg: volatile runtime {sym}: {e}"))
                            });
                        encoded_map.insert(sym.clone(), func);
                        internal_symbols.insert(sym.clone());
                        plan0.2.insert(sym, SymbolBinding::Local);
                    }
                }
            }
        }
        let vcopy = crate::volatile::copy_symbol(tcx);
        if all_refs.contains(&vcopy)
            && !encoded_map.contains_key(&vcopy)
            && !adapters.contains_key(&vcopy)
        {
            let func = crate::machine::volatile_copy_runtime(&vcopy).unwrap_or_else(|e| {
                tcx.dcx()
                    .fatal(format!("kfrc-cfg: volatile copy runtime {vcopy}: {e}"))
            });
            encoded_map.insert(vcopy.clone(), func);
            internal_symbols.insert(vcopy.clone());
            plan0.2.insert(vcopy, SymbolBinding::Local);
        }
        let clmul = crate::volatile::clmul_symbol(tcx);
        if all_refs.contains(&clmul)
            && !encoded_map.contains_key(&clmul)
            && !adapters.contains_key(&clmul)
        {
            let func = kfrc_cranelift::lower_clmul_u64(&clmul);
            encoded_map.insert(clmul.clone(), func);
            internal_symbols.insert(clmul.clone());
            plan0.2.insert(clmul, SymbolBinding::Local);
        }
    }
    let t_codegen = cfg.phase_timings.then(std::time::Instant::now);

    // 3. Crate-level Reachable-Relocation Dead Internal Function Elimination!
    //    Any internal helper fully inlined into its callers has zero remaining machine
    //    relocations and is omitted from `.text` completely.
    let mut live_symbols: HashSet<String> = HashSet::default();
    let mut bfs: Vec<String> = if cfg.optimize {
        root_symbols.into_iter().collect()
    } else {
        encoded_map
            .keys()
            .chain(adapters.keys())
            .cloned()
            .collect()
    };
    while let Some(sym) = bfs.pop() {
        if !live_symbols.insert(sym.clone()) {
            continue;
        }
        if let Some(enc) = encoded_map.get(&sym) {
            for target in enc.references() {
                if !live_symbols.contains(target) {
                    bfs.push(target.to_owned());
                }
            }
        } else if let Some((enc, objs)) = adapters.get(&sym) {
            for target in enc.references() {
                if !live_symbols.contains(target) {
                    bfs.push(target.to_owned());
                }
            }
            for obj in objs {
                for r in &obj.relocations {
                    if !live_symbols.contains(&r.target) {
                        bfs.push(r.target.clone());
                    }
                }
            }
        }
        if let Some(obj) = all_data.get(&sym) {
            for r in &obj.relocations {
                if !live_symbols.contains(&r.target) {
                    bfs.push(r.target.clone());
                }
            }
        }
    }

    let is_executable = tcx.crate_types().contains(&CrateType::Executable);
    let mut emitted_symbols = HashSet::default();
    let mut emitted_data_owner: HashMap<String, usize> = HashMap::default();
    let mut emitted_fn_owner: HashMap<String, usize> = HashMap::default();
    let mut object_tasks: Vec<(String, std::path::PathBuf, Vec<ObjectFunction>, Vec<kfrc_body::DataObject>)> =
        Vec::with_capacity(cgu_plans.len());
    let mut emitted_text_bytes = 0usize;
    let mut emitted_fn_count = 0usize;
    let mut omitted_internal = 0usize;

    for (name, is_primary, cgu_fns, raw_data_objects) in cgu_plans {
        let task_idx = object_tasks.len();
        let mut functions = Vec::new();
        let mut data_objects = Vec::new();
        for obj in raw_data_objects {
            if emitted_data_owner.contains_key(&obj.symbol) {
                continue;
            }
            emitted_data_owner.insert(obj.symbol.clone(), task_idx);
            data_objects.push(obj);
        }
        for (sym, binding) in cgu_fns {
            if !emitted_symbols.insert(sym.clone()) {
                continue;
            }
            if cfg.optimize && internal_symbols.contains(&sym) && !live_symbols.contains(&sym) {
                omitted_internal += 1;
                continue;
            }
            if let Some((adapter_fn, adapter_data)) = adapters.remove(&sym) {
                emitted_text_bytes += adapter_fn.bytes.len();
                emitted_fn_count += 1;
                emitted_fn_owner.insert(sym, task_idx);
                functions.push(ObjectFunction {
                    function: adapter_fn,
                    binding,
                });
                for obj in adapter_data {
                    if !emitted_data_owner.contains_key(&obj.symbol) {
                        emitted_data_owner.insert(obj.symbol.clone(), task_idx);
                        data_objects.push(obj);
                    }
                }
            } else if let Some(encoded) = encoded_map.remove(&sym) {
                emitted_text_bytes += encoded.bytes.len();
                emitted_fn_count += 1;
                emitted_fn_owner.insert(sym, task_idx);
                functions.push(ObjectFunction {
                    function: encoded,
                    binding,
                });
            }
        }
        if is_executable
            && let Some(wrapper) = shell_entry::entry_wrapper(tcx, is_primary, &functions)
        {
            functions.push(wrapper);
        }
        // Skip empty non-primary CGUs (common under `-C codegen-units=16` after dead internal
        // helper pruning) to avoid wasted ELF serialization and `ar` archiving overhead!
        if !is_primary && task_idx > 0 && functions.is_empty() && data_objects.is_empty() {
            continue;
        }
        let path = outputs.temp_path_for_cgu(OutputType::Object, &name, invocation_temp);
        object_tasks.push((name, path, functions, data_objects));
    }

    // Ensure every live `DataObject` (including merged descriptor tables) is emitted in some CGU,
    // and promote any `Local` function or `DataObject` referenced from another CGU to `Weak { hidden: true }`
    // so multi-CGU linking resolves cross-CGU inlined/ICF references cleanly!
    if !object_tasks.is_empty() {
        for (sym, obj) in all_data {
            if live_symbols.contains(&sym) && !emitted_data_owner.contains_key(&sym) {
                emitted_data_owner.insert(sym, 0);
                object_tasks[0].3.push(obj);
            }
        }
        let mut cross_cgu_fns: HashSet<String> = HashSet::default();
        let mut cross_cgu_data: HashSet<String> = HashSet::default();
        for (cgu_idx, (_, _, functions, data_objects)) in object_tasks.iter().enumerate() {
            for f in functions {
                for target in f.function.references() {
                    if let Some(&owner) = emitted_fn_owner.get(target)
                        && owner != cgu_idx
                    {
                        cross_cgu_fns.insert(target.to_owned());
                    }
                    if let Some(&owner) = emitted_data_owner.get(target)
                        && owner != cgu_idx
                    {
                        cross_cgu_data.insert(target.to_owned());
                    }
                }
            }
            for obj in data_objects {
                for r in &obj.relocations {
                    if let Some(&owner) = emitted_fn_owner.get(&r.target)
                        && owner != cgu_idx
                    {
                        cross_cgu_fns.insert(r.target.clone());
                    }
                    if let Some(&owner) = emitted_data_owner.get(&r.target)
                        && owner != cgu_idx
                    {
                        cross_cgu_data.insert(r.target.clone());
                    }
                }
            }
        }
        for (_, _, functions, data_objects) in &mut object_tasks {
            for f in functions {
                if f.binding == SymbolBinding::Local && cross_cgu_fns.contains(&f.function.symbol) {
                    f.binding = SymbolBinding::Weak { hidden: true };
                }
            }
            for obj in data_objects {
                if obj.binding == kfrc_body::DataBinding::Local
                    && cross_cgu_data.contains(&obj.symbol)
                {
                    obj.binding = kfrc_body::DataBinding::Weak { hidden: true };
                }
            }
        }
    }

    let modules = pool
        .map(object_tasks, |(name, path, functions, data_objects)| {
            let bytes = kfrc_object::write_object_with_data(&functions, &data_objects)
                .map_err(|error| format!("kfrc-cfg: {error}"))?;
            fs::write(&path, bytes)
                .map_err(|error| format!("kfrc-cfg: writing {}: {error}", path.display()))?;
            Ok::<_, String>(CompiledModule {
                name,
                kind: ModuleKind::Regular,
                object: Some(path),
                dwarf_object: None,
                bytecode: None,
                assembly: None,
                llvm_ir: None,
                links_from_incr_cache: Vec::new(),
            })
        })
        .into_iter()
        .map(|res| res.unwrap_or_else(|error| tcx.dcx().fatal(error)))
        .collect();
    drop(pool);

    if let (Some(t0), Some(tc), Some(te), Some(tb), Some(tg)) =
        (t_start, t_collect, t_extract, t_build, t_codegen)
    {
        let t_end = std::time::Instant::now();
        let ms = |a: std::time::Instant, b: std::time::Instant| {
            b.duration_since(a).as_secs_f64() * 1000.0
        };
        eprintln!(
            "kfrc-cfg {crate_name} ({threads}T): fns={emitted_fn_count} omitted={omitted_internal} inlined={total_inlined} shape_eq={shape_dedup} text={emitted_text_bytes}B | collect={:.1}ms extract={:.1}ms build={:.1}ms opt+cg={:.1}ms obj={:.1}ms TOTAL={:.1}ms",
            ms(t0, tc),
            ms(tc, te),
            ms(te, tb),
            ms(tb, tg),
            ms(tg, t_end),
            ms(t0, t_end),
        );
    }

    let target_cpu = tcx
        .sess
        .opts
        .cg
        .target_cpu
        .clone()
        .unwrap_or_else(|| tcx.sess.target.cpu.to_string());
    Box::new(OngoingCodegen {
        modules,
        allocator_module: allocator::codegen(tcx),
        crate_info: CrateInfo::new(tcx, target_cpu),
        measurement,
    })
}
