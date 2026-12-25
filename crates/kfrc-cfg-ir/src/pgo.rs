//! Sample-based Profile-Guided Optimization (`KFRC_PGO_PROFILE`) support.
//!
//! Parses function-level hardware PMU sample profiles from either:
//! 1. Simple `<symbol> <weight>` or `<weight> <symbol>` text lines (`#` comments ignored), or
//! 2. Direct `perf report --stdio --no-children -n` output.
//!
//! Lookups check exact mangled symbol names first and fall back to Rust crate-hash-stripped
//! canonical names (`Cs<base62>_` in v0 mangling, `17h<16hex>E` in legacy mangling), so
//! profiles collected on one build cleanly guide subsequent rebuilds even across crate-hash
//! changes.

use std::path::Path;

use kfrc_body::fx_hash::HashMap;

/// Normalized hotness tier derived from sample share (`samples / total_samples`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgoHeat {
    /// `>= 2.0%` of total profile samples (top inner loops & hot dispatchers).
    VeryHot,
    /// `>= 0.2%` of total profile samples (hot call-chain helpers).
    Hot,
    /// Non-zero samples (`< 0.2%`).
    Warm,
    /// Zero samples observed in an active profile.
    Cold,
}

/// Immutable sample-PGO profile loaded once per process into [`crate::PassEnv`].
#[derive(Clone, Debug, Default)]
pub struct SamplePgoProfile {
    exact: HashMap<String, u64>,
    normalized: HashMap<String, u64>,
    exact_max_share: HashMap<String, f64>,
    norm_max_share: HashMap<String, f64>,
    total_samples: u64,
    section_count: u32,
}

impl SamplePgoProfile {
    /// Load and parse a sample profile from disk. Returns `None` if unreadable or empty.
    pub fn load_file(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        let prof = Self::parse(&text);
        prof.is_active().then_some(prof)
    }

    /// Parse sample counts from either `<symbol> <count>` lines or single/multi-section
    /// `perf report --stdio` text. When multiple `# Samples:` sections are present, each
    /// section is normalized independently so short-running workloads are not drowned out
    /// by longer-running workloads.
    pub fn parse(text: &str) -> Self {
        let mut prof = Self::default();
        let mut sec_exact: HashMap<String, (u64, f64)> = HashMap::default();
        let mut sec_norm: HashMap<String, (u64, f64)> = HashMap::default();
        let mut sec_total: u64 = 0;
        let flush_section = |prof: &mut Self,
                             sec_exact: &mut HashMap<String, (u64, f64)>,
                             sec_norm: &mut HashMap<String, (u64, f64)>,
                             sec_total: &mut u64| {
            if *sec_total == 0 {
                return;
            }
            prof.section_count = prof.section_count.saturating_add(1);
            let denom = (*sec_total).max(1) as f64;
            for (sym, (w, pct_sum)) in sec_exact.drain() {
                let share = if pct_sum > 0.0 { (pct_sum / 100.0).clamp(0.0, 1.0) } else { w as f64 / denom };
                let e = prof.exact_max_share.entry(sym).or_insert(0.0);
                if share > *e {
                    *e = share;
                }
            }
            for (norm, (w, pct_sum)) in sec_norm.drain() {
                let share = if pct_sum > 0.0 { (pct_sum / 100.0).clamp(0.0, 1.0) } else { w as f64 / denom };
                let e = prof.norm_max_share.entry(norm).or_insert(0.0);
                if share > *e {
                    *e = share;
                }
            }
            *sec_total = 0;
        };

        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('#') {
                if line.starts_with("# Samples:") && sec_total > 0 {
                    flush_section(&mut prof, &mut sec_exact, &mut sec_norm, &mut sec_total);
                }
                continue;
            }
            if let Some((sym, weight, pct)) = parse_profile_line(line)
                && weight > 0
                && !sym.is_empty()
            {
                prof.insert(sym, weight);
                sec_total = sec_total.saturating_add(weight);
                let pct_v = pct.unwrap_or(0.0);
                let ee = sec_exact.entry(sym.to_owned()).or_insert((0, 0.0));
                ee.0 = ee.0.saturating_add(weight);
                ee.1 += pct_v;
                let norm = normalize_rust_symbol(sym);
                let ne = sec_norm.entry(norm).or_insert((0, 0.0));
                ne.0 = ne.0.saturating_add(weight);
                ne.1 += pct_v;
            }
        }
        flush_section(&mut prof, &mut sec_exact, &mut sec_norm, &mut sec_total);
        prof
    }

    fn insert(&mut self, sym: &str, weight: u64) {
        self.total_samples = self.total_samples.saturating_add(weight);
        *self.exact.entry(sym.to_owned()).or_insert(0) += weight;
        let norm = normalize_rust_symbol(sym);
        let entry = self.normalized.entry(norm).or_insert(0);
        *entry = (*entry).max(weight);
    }

    /// True if at least one positive sample count was loaded.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.total_samples > 0
    }

    /// Total weight across all parsed entries.
    #[inline]
    pub fn total_samples(&self) -> u64 {
        self.total_samples
    }

    /// Raw sample weight for `symbol` (exact match first, then hash-normalized fallback).
    pub fn samples_of(&self, symbol: &str) -> u64 {
        if let Some(&w) = self.exact.get(symbol) {
            return w;
        }
        let norm = normalize_rust_symbol(symbol);
        self.normalized.get(&norm).copied().unwrap_or(0)
    }

    /// Fraction of samples attributed to `symbol` in `[0.0, 1.0]`.
    /// For multi-section profiles, returns the maximum within-section share across workloads.
    #[inline]
    pub fn share_of(&self, symbol: &str) -> f64 {
        if self.total_samples == 0 {
            return 0.0;
        }
        if self.section_count > 1 {
            if let Some(&s) = self.exact_max_share.get(symbol) {
                return s;
            }
            let norm = normalize_rust_symbol(symbol);
            return self.norm_max_share.get(&norm).copied().unwrap_or(0.0);
        }
        self.samples_of(symbol) as f64 / self.total_samples as f64
    }

    /// Classify `symbol` into a discrete [`PgoHeat`] tier.
    #[inline]
    pub fn heat_of(&self, symbol: &str) -> PgoHeat {
        if self.samples_of(symbol) == 0 {
            return PgoHeat::Cold;
        }
        let share = self.share_of(symbol);
        if share >= 0.02 {
            PgoHeat::VeryHot
        } else if share >= 0.002 {
            PgoHeat::Hot
        } else {
            PgoHeat::Warm
        }
    }

    #[inline]
    pub fn is_hot(&self, symbol: &str) -> bool {
        matches!(self.heat_of(symbol), PgoHeat::Hot | PgoHeat::VeryHot)
    }

    #[inline]
    pub fn is_very_hot(&self, symbol: &str) -> bool {
        matches!(self.heat_of(symbol), PgoHeat::VeryHot)
    }
}

/// Strip Rust crate disambiguators (`Cs<alnum>_` in v0 mangling and `17h<16hex>E` in legacy)
/// so profiles match across rebuilds with different `-C metadata` hashes.
pub fn normalize_rust_symbol(sym: &str) -> String {
    let bytes = sym.as_bytes();
    let mut out = String::with_capacity(sym.len());
    let mut i = 0usize;
    while i < bytes.len() {
        // Rust v0 crate disambiguator: `Cs<base62>_`
        if i + 3 < bytes.len() && bytes[i] == b'C' && bytes[i + 1] == b's' {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_alphanumeric() {
                j += 1;
            }
            if j > i + 2 && j < bytes.len() && bytes[j] == b'_' {
                out.push_str("Cs_");
                i = j + 1;
                continue;
            }
        }
        // Rust legacy symbol hash suffix: `17h<16hex>E`
        if i + 20 == bytes.len()
            && &bytes[i..i + 3] == b"17h"
            && bytes[i + 19] == b'E'
            && bytes[i + 3..i + 19].iter().all(u8::is_ascii_hexdigit)
        {
            out.push_str("17hE");
            break;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn parse_profile_line(line: &str) -> Option<(&str, u64, Option<f64>)> {
    // Format 1: `perf report --stdio --no-children -n`:
    //   `43.10%   1361  bench_kfrc  [.] _RNv...`
    // or without `-n`:
    //   `43.10%  bench_kfrc  [.] _RNv...`
    if let Some(pct_end) = line.find('%') {
        let pct_str = line[..pct_end].trim();
        if let Ok(pct) = pct_str.parse::<f64>() {
            let rest = line[pct_end + 1..].trim();
            // Skip kernel `[k]` / unresolved hex addresses; keep user-space `[.] <sym>`.
            let sym_part = if let Some(idx) = rest.find("[.]") {
                rest[idx + 3..].trim()
            } else {
                return None;
            };
            let sym = sym_part.split_whitespace().next()?;
            if sym.starts_with("0x") {
                return None;
            }
            // Prefer explicit integer sample count right after `%` when present.
            let first_tok = rest.split_whitespace().next()?;
            let weight = first_tok
                .parse::<u64>()
                .ok()
                .unwrap_or_else(|| (pct * 1000.0).round().max(0.0) as u64);
            return Some((sym, weight, Some(pct)));
        }
    }

    // Format 2: `<symbol> <weight>` or `<weight> <symbol>`.
    let mut parts = line.split_whitespace();
    let a = parts.next()?;
    let b = parts.next()?;
    if let Ok(w) = b.parse::<u64>() {
        return Some((a, w, None));
    }
    if let Ok(w) = a.parse::<u64>() {
        return Some((b, w, None));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_perf_report_and_kv_profiles_with_hash_normalization() {
        let text = r#"
# Samples: 4K of event 'cycles'
  42.50%   1700  bench_kfrc  [.] _RNvMNtCs4YF0TEa3DsJ_6driver2jqNtB2_6Parser4atom
  10.00%    400  bench_kfrc  [.] _RNvMNtCs4YF0TEa3DsJ_6driver2jqNtB2_6Parser6digits
   0.10%      4  bench_kfrc  [.] _ZN4core3fmt5write17h0123456789abcdefE
   5.00%    200  [kernel]    [k] __do_page_fault
custom_hot_fn 1896
"#;
        let prof = SamplePgoProfile::parse(text);
        assert!(prof.is_active());
        assert_eq!(prof.total_samples(), 4000);
        // Exact match
        assert_eq!(prof.heat_of("_RNvMNtCs4YF0TEa3DsJ_6driver2jqNtB2_6Parser4atom"), PgoHeat::VeryHot);
        // Different crate disambiguator hash still matches via normalization!
        assert_eq!(prof.heat_of("_RNvMNtCsZZZZZZZZZZZ_6driver2jqNtB2_6Parser6digits"), PgoHeat::VeryHot);
        assert_eq!(prof.heat_of("_ZN4core3fmt5write17hfedcba9876543210E"), PgoHeat::Warm);
        assert_eq!(prof.heat_of("custom_hot_fn"), PgoHeat::VeryHot);
        assert_eq!(prof.heat_of("never_sampled_cold_fn"), PgoHeat::Cold);
        assert_eq!(prof.samples_of("__do_page_fault"), 0);
    }

    #[test]
    fn multi_section_perf_report_normalizes_short_workloads_independently() {
        let text = r#"
# Samples: 100K of event 'cycles'
  95.00%  95000  bench_kfrc  [.] btree_hot_loop
   0.50%    500  bench_kfrc  [.] btree_helper
# Samples: 50 of event 'cycles'
  40.00%     20  bench_kfrc  [.] jq_short_hot
   1.00%      1  bench_kfrc  [.] jq_short_helper
"#;
        let prof = SamplePgoProfile::parse(text);
        assert_eq!(prof.heat_of("btree_hot_loop"), PgoHeat::VeryHot);
        assert_eq!(prof.heat_of("btree_helper"), PgoHeat::Hot);
        // Without per-section normalization, 20 / 95521 = 0.02% would drop to Warm!
        assert_eq!(prof.heat_of("jq_short_hot"), PgoHeat::VeryHot);
        assert_eq!(prof.heat_of("jq_short_helper"), PgoHeat::Hot);
        assert_eq!(prof.heat_of("unseen_cold"), PgoHeat::Cold);
    }
}
