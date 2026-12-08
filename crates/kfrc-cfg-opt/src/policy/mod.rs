//! Optimization policy modules cleanly separated from IR mechanics.
//!
//! `policy::inline` owns the 3-stage `InlinePolicy` (Stage A hard safety guardrails,
//! Stage B hot-priority prescan, Stage C continuous projected-size cost model).

pub mod inline;
