//! Expose a proved, effect-free return path without cloning the other arm.

use super::{CompileError, CrateGraphs};

impl CrateGraphs {
    pub(crate) fn infer_conditional_returns(&mut self) {
        self.conditional_returns = kfrc_son::ConditionalReturns::default();
        let cfg = crate::config::get();
        if !cfg.optimize || !cfg.conditional_returns {
            return;
        }
        // Promotion has completed and local inlining preserves each callee's
        // semantics and signature. The table belongs to this crate snapshot;
        // neither FunctionGraph nor CallTarget stores the proof.
        self.conditional_returns =
            kfrc_son::ConditionalReturns::infer_exact(&self.bodies, &self.internal);
    }

    pub(crate) fn simplify_conditional_returns(
        &self,
        graph: &mut kfrc_son::FunctionGraph,
    ) -> Result<(), CompileError> {
        if !self.conditional_returns.has_candidates(graph) {
            return Ok(());
        }
        let stats = self
            .conditional_returns
            .fold_calls(graph)
            .map_err(|error| CompileError {
                symbol: graph.symbol.clone(),
                message: format!("conditional returns: {error}"),
            })?;
        if stats.calls_split != 0 {
            kfrc_son::optimize_specialized_seams(graph, &stats.dirty_nodes, &stats.argument_slots)
                .map_err(|error| CompileError {
                    symbol: graph.symbol.clone(),
                    message: format!("conditional return cleanup: {error}"),
                })?;
        }
        if crate::config::get().verbose_stats() {
            eprintln!("kfrc conditional returns {}: {stats:?}", graph.symbol);
        }
        Ok(())
    }
}
