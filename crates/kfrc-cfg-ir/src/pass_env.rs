//! Process-wide diagnostic, verification, tuning, and pass-bisection switches for `kfrc-cfg`.
//!
//! All `KFRC_*` environment variables consumed inside `kfrc-cfg-{ir,opt,x64,cfg}` are parsed
//! once here into a single `OnceLock<PassEnv>` so hot paths never invoke `std::env::var`.

use std::sync::OnceLock;

use kfrc_body::fx_hash::HashSet;

use crate::ir::Function;
use crate::pgo::SamplePgoProfile;

/// Process-wide diagnostic / verification / tuning switches:
/// - `KFRC_VERIFY=1`: verify IR at key pipeline boundaries (`"0"` explicitly disables).
/// - `KFRC_VERIFY_EACH_PASS=1` / `KFRC_VERIFY_PASSES=1`: run `verify_function_strict`
///   after every individual optimization pass.
/// - `KFRC_OPT_DISABLE=pass1,pass2`: skip named passes (e.g. `lattice`, `forward`, `perceus`,
///   `heap2stack`, `rotate`, `bce`, `licm`, `promote`, `runroll`, `unroll`, `memcpyopt`,
///   `straight_line_dse`, `endian_combine`, `store_merge`, `legalize`, `shrink_wrap`).
/// - `KFRC_PRINT_AFTER=<pass>`: print dumped IR to stderr right after the named pass.
/// - `KFRC_FN_ALIGN=16|32|64`: override loop/SIMD entry alignment (default: 32 B for vector loops, 16 B for scalar loops).
/// - `KFRC_INLINE_ORDINARY`, `KFRC_INLINE_HOT`, `KFRC_INLINE_HOT_TOTAL`,
///   `KFRC_INLINE_ORD_TOTAL`, `KFRC_INLINE_STATS=1`: inliner cost budgets & telemetry.
#[derive(Debug)]
pub struct PassEnv {
    pub verify: bool,
    pub verify_each_pass: bool,
    pub disabled: HashSet<String>,
    pub print_after: Option<String>,
    pub fn_align: u64,
    pub hot_simd_align: u64,
    pub inline_ordinary: u32,
    pub inline_hot: u32,
    pub inline_hot_total: u32,
    pub inline_ord_total: u32,
    pub inline_stats: bool,
    pub dump_wimmer: bool,
    pub pgo_profile: Option<SamplePgoProfile>,
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| !v.is_empty() && v != "0")
}

fn env_u32(name: &str, default: u32) -> u32 {
    std::env::var(name).ok().and_then(|s| s.parse::<u32>().ok()).unwrap_or(default)
}

impl PassEnv {
    pub fn get() -> &'static Self {
        static ENV: OnceLock<PassEnv> = OnceLock::new();
        ENV.get_or_init(|| {
            let verify = env_truthy("KFRC_VERIFY");
            let verify_each_pass = env_truthy("KFRC_VERIFY_EACH_PASS") || env_truthy("KFRC_VERIFY_PASSES");
            let mut disabled = HashSet::default();
            if let Ok(raw) = std::env::var("KFRC_OPT_DISABLE") {
                for tok in raw.split(',') {
                    let t = tok.trim();
                    if !t.is_empty() {
                        disabled.insert(t.to_ascii_lowercase());
                    }
                }
            }
            let print_after =
                std::env::var("KFRC_PRINT_AFTER").ok().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
            let fn_align = std::env::var("KFRC_FN_ALIGN")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&a| a.is_power_of_two() && (16..=64).contains(&a));
            let pgo_profile = std::env::var_os("KFRC_PGO_PROFILE")
                .filter(|p| !p.is_empty())
                .and_then(|p| SamplePgoProfile::load_file(std::path::Path::new(&p)));
            PassEnv {
                verify,
                verify_each_pass,
                disabled,
                print_after,
                fn_align: fn_align.unwrap_or(16),
                hot_simd_align: fn_align.unwrap_or(32),
                inline_ordinary: env_u32("KFRC_INLINE_ORDINARY", 16),
                inline_hot: env_u32("KFRC_INLINE_HOT", 68),
                inline_hot_total: env_u32("KFRC_INLINE_HOT_TOTAL", 360),
                inline_ord_total: env_u32("KFRC_INLINE_ORD_TOTAL", 64),
                inline_stats: env_truthy("KFRC_INLINE_STATS"),
                dump_wimmer: std::env::var_os("KFRC_DUMP_WIMMER").is_some(),
                pgo_profile,
            }
        })
    }

    #[inline]
    pub fn should_verify(&self) -> bool {
        cfg!(debug_assertions) || self.verify
    }

    #[inline]
    pub fn is_disabled(&self, pass: &str) -> bool {
        !self.disabled.is_empty() && self.disabled.contains(pass)
    }

    /// Run per-pass verification and optional IR dump right after `pass_name`.
    #[inline]
    pub fn post_pass(&self, func: &Function, pass_name: &str) {
        if self.verify_each_pass {
            if let Err(e) = crate::verify::verify_function_strict(func) {
                panic!("KFRC_VERIFY_EACH_PASS failed after `{pass_name}` in `{}`: {e}", func.symbol);
            }
        }
        if self.print_after.as_deref() == Some(pass_name) {
            eprintln!("=== KFRC_PRINT_AFTER={pass_name} `{}` ===\n{}", func.symbol, crate::dump::dump_function(func));
        }
    }
}
