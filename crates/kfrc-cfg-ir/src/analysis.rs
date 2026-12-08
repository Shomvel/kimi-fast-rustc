//! Unified 5-dimensional dirty-epoch `AnalysisCache` with `graph_id` isolation.
//!
//! Eliminates redundant `DomTree` / `predecessors` / `RPO` / `EscapeState` / `FactLattice`
//! recomputations while guaranteeing zero silent staleness:
//! - Bound to `Function::graph_id`: swapping to a new double-buffered `CopyingPhase` output
//!   graph automatically invalidates all cached `ValueId`/`BlockId`-indexed analyses.
//! - `FactLattice` and `EscapeState` are keyed by composite `(cfg_epoch, def_epoch)` so
//!   mutating ONLY CFG edge arguments (`cfg_epoch`) forces recomputation!
//! - `Function::set_fact` does NOT bump `def_epoch`, preventing `solve_combined_lattice`
//!   from self-invalidating its own cache entry.
//! - Under `KFRC_VERIFY=1`, cache hits for `DomTree` / `predecessors` cross-check against
//!   fresh recomputation so any untracked CFG mutation fails loudly.

use crate::alias::EscapeState;
use crate::ir::{BlockId, DomTree, Function};
use crate::pass_env::PassEnv;

#[derive(Clone, Debug, Default)]
pub struct AnalysisCache {
    graph_id: u64,
    dom: Option<(u32, DomTree)>,
    preds: Option<(u32, Vec<Vec<BlockId>>)>,
    rpo: Option<(u32, Vec<BlockId>)>,
    escapes: Option<((u32, u32), Vec<(EscapeState, EscapeState)>)>,
    lattice_clean: Option<(u64, u32, u32)>,
    memcpyopt_clean: Option<(u64, u32, u32, u32)>,
    dse_clean: Option<(u64, u32, u32, u32)>,
    store_coalesce_clean: Option<(u64, u32, u32, u32)>,
    pub skipped: u32,
}

impl AnalysisCache {
    pub fn new(func: &Function) -> Self {
        Self {
            graph_id: func.graph_id,
            ..Self::default()
        }
    }

    #[inline]
    fn sync_graph(&mut self, func: &Function) {
        if self.graph_id != func.graph_id {
            self.graph_id = func.graph_id;
            self.dom = None;
            self.preds = None;
            self.rpo = None;
            self.escapes = None;
            self.lattice_clean = None;
            self.memcpyopt_clean = None;
            self.dse_clean = None;
            self.store_coalesce_clean = None;
        }
    }

    /// Clear all cached structural analyses (e.g. after a pass mutates CFG directly).
    pub fn invalidate_all(&mut self) {
        self.dom = None;
        self.preds = None;
        self.rpo = None;
        self.escapes = None;
        self.lattice_clean = None;
        self.memcpyopt_clean = None;
        self.dse_clean = None;
        self.store_coalesce_clean = None;
    }

    /// Return cached `DomTree` (keyed by `(graph_id, cfg_epoch)`).
    /// Under `KFRC_VERIFY=1`, cross-checks cache hits against fresh `DomTree::build`.
    pub fn dom(&mut self, func: &Function) -> &DomTree {
        self.sync_graph(func);
        let hit = self.dom.as_ref().is_some_and(|(ep, _)| *ep == func.cfg_epoch);
        if hit {
            if PassEnv::get().verify {
                let fresh = DomTree::build(func);
                let cached = &self.dom.as_ref().unwrap().1;
                assert_eq!(
                    cached.rpo, fresh.rpo,
                    "AnalysisCache::dom epoch drift on `{}` (rpo mismatch at cfg_epoch={})",
                    func.symbol, func.cfg_epoch
                );
                assert_eq!(
                    cached.idom, fresh.idom,
                    "AnalysisCache::dom epoch drift on `{}` (idom mismatch at cfg_epoch={})",
                    func.symbol, func.cfg_epoch
                );
            }
        } else {
            self.dom = Some((func.cfg_epoch, DomTree::build(func)));
        }
        &self.dom.as_ref().unwrap().1
    }

    /// Return cached CFG predecessor lists (keyed by `(graph_id, cfg_epoch)`).
    pub fn preds(&mut self, func: &Function) -> &[Vec<BlockId>] {
        self.sync_graph(func);
        let hit = self
            .preds
            .as_ref()
            .is_some_and(|(ep, _)| *ep == func.cfg_epoch);
        if hit {
            if PassEnv::get().verify {
                let fresh = func.predecessors();
                let cached = &self.preds.as_ref().unwrap().1;
                assert_eq!(
                    *cached, fresh,
                    "AnalysisCache::preds epoch drift on `{}` at cfg_epoch={}",
                    func.symbol, func.cfg_epoch
                );
            }
        } else {
            self.preds = Some((func.cfg_epoch, func.predecessors()));
        }
        &self.preds.as_ref().unwrap().1
    }

    /// Return cached RPO block order (keyed by `(graph_id, cfg_epoch)`).
    pub fn rpo(&mut self, func: &Function) -> &[BlockId] {
        self.sync_graph(func);
        let hit = self
            .rpo
            .as_ref()
            .is_some_and(|(ep, _)| *ep == func.cfg_epoch);
        if !hit {
            if let Some((ep, dom)) = &self.dom
                && *ep == func.cfg_epoch
            {
                self.rpo = Some((func.cfg_epoch, dom.rpo.clone()));
            } else {
                self.rpo = Some((func.cfg_epoch, func.compute_rpo()));
            }
        }
        &self.rpo.as_ref().unwrap().1
    }

    /// Ensure CFG loop depths and flow-sensitive `EscapeState` are up to date for
    /// composite key `(graph_id, cfg_epoch, def_epoch)`.
    pub fn ensure_escapes(&mut self, func: &mut Function) -> &[(EscapeState, EscapeState)] {
        self.sync_graph(func);
        let key = (func.cfg_epoch, func.def_epoch);
        let hit = self.escapes.as_ref().is_some_and(|(k, _)| *k == key);
        if !hit {
            func.analyze_cfg_and_escapes();
            let states = func
                .blocks
                .iter()
                .map(|b| (b.escape_in, b.escape_out))
                .collect();
            self.escapes = Some((key, states));
        } else if PassEnv::get().verify {
            let mut probe = func.clone();
            probe.analyze_cfg_and_escapes();
            let fresh: Vec<(EscapeState, EscapeState)> = probe
                .blocks
                .iter()
                .map(|b| (b.escape_in, b.escape_out))
                .collect();
            let cached = &self.escapes.as_ref().unwrap().1;
            assert_eq!(
                *cached, fresh,
                "AnalysisCache::escapes epoch drift on `{}` at (cfg={}, def={})",
                func.symbol, func.cfg_epoch, func.def_epoch
            );
        }
        &self.escapes.as_ref().unwrap().1
    }

    #[inline]
    pub fn is_lattice_fresh(&mut self, func: &Function) -> bool {
        self.sync_graph(func);
        self.lattice_clean == Some((func.graph_id, func.cfg_epoch, func.def_epoch))
    }

    #[inline]
    pub fn mark_lattice_fresh(&mut self, func: &Function) {
        self.sync_graph(func);
        self.lattice_clean = Some((func.graph_id, func.cfg_epoch, func.def_epoch));
    }

    #[inline]
    pub fn is_memcpyopt_fresh(&mut self, func: &Function) -> bool {
        self.sync_graph(func);
        self.memcpyopt_clean
            == Some((
                func.graph_id,
                func.cfg_epoch,
                func.mem_epoch,
                func.slot_epoch,
            ))
    }

    #[inline]
    pub fn mark_memcpyopt_fresh(&mut self, func: &Function) {
        self.sync_graph(func);
        self.memcpyopt_clean = Some((
            func.graph_id,
            func.cfg_epoch,
            func.mem_epoch,
            func.slot_epoch,
        ));
    }

    #[inline]
    pub fn is_dse_fresh(&mut self, func: &Function) -> bool {
        self.sync_graph(func);
        self.dse_clean
            == Some((
                func.graph_id,
                func.cfg_epoch,
                func.mem_epoch,
                func.slot_epoch,
            ))
    }

    #[inline]
    pub fn mark_dse_fresh(&mut self, func: &Function) {
        self.sync_graph(func);
        self.dse_clean = Some((
            func.graph_id,
            func.cfg_epoch,
            func.mem_epoch,
            func.slot_epoch,
        ));
    }

    #[inline]
    pub fn is_store_coalesce_fresh(&mut self, func: &Function) -> bool {
        self.sync_graph(func);
        self.store_coalesce_clean
            == Some((
                func.graph_id,
                func.cfg_epoch,
                func.mem_epoch,
                func.slot_epoch,
            ))
    }

    #[inline]
    pub fn mark_store_coalesce_fresh(&mut self, func: &Function) {
        self.sync_graph(func);
        self.store_coalesce_clean = Some((
            func.graph_id,
            func.cfg_epoch,
            func.mem_epoch,
            func.slot_epoch,
        ));
    }
}
