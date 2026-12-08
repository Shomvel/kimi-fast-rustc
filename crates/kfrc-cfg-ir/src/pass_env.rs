//! Process-wide diagnostic, verification, and pass-bisection switches for `kfrc-cfg`.

use std::sync::OnceLock;

use kfrc_body::fx_hash::HashSet;

use crate::ir::Function;

/// Process-wide diagnostic / verification / bisection switches (inspired by `forge-opt`):
/// - `KFRC_VERIFY=1`: verify IR at key pipeline boundaries.
/// - `KFRC_VERIFY_EACH_PASS=1`: run `verify_function_strict` (SSA dominance + CFG/has_loops/table
///   consistency) after EVERY individual optimization pass.
/// - `KFRC_OPT_DISABLE=pass1,pass2`: skip named passes (e.g. `lattice`, `forward`, `perceus`,
///   `heap2stack`, `rotate`, `bce`, `licm`, `promote`, `runroll`, `unroll`, `memcpyopt`, `legalize`,
///   `shrink_wrap`).
/// - `KFRC_PRINT_AFTER=<pass>`: print dumped IR to stderr right after the named pass.
#[derive(Debug)]
pub struct PassEnv {
    pub verify: bool,
    pub verify_each_pass: bool,
    pub disabled: HashSet<String>,
    pub print_after: Option<String>,
}

impl PassEnv {
    pub fn get() -> &'static Self {
        static ENV: OnceLock<PassEnv> = OnceLock::new();
        ENV.get_or_init(|| {
            let verify = std::env::var_os("KFRC_VERIFY").is_some();
            let verify_each_pass = std::env::var_os("KFRC_VERIFY_EACH_PASS").is_some();
            let mut disabled = HashSet::default();
            if let Ok(raw) = std::env::var("KFRC_OPT_DISABLE") {
                for tok in raw.split(',') {
                    let t = tok.trim();
                    if !t.is_empty() {
                        disabled.insert(t.to_ascii_lowercase());
                    }
                }
            }
            let print_after = std::env::var("KFRC_PRINT_AFTER")
                .ok()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            PassEnv {
                verify,
                verify_each_pass,
                disabled,
                print_after,
            }
        })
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
                panic!(
                    "KFRC_VERIFY_EACH_PASS failed after `{pass_name}` in `{}`: {e}",
                    func.symbol
                );
            }
        }
        if self.print_after.as_deref() == Some(pass_name) {
            eprintln!(
                "=== KFRC_PRINT_AFTER={pass_name} `{}` ===\n{}",
                func.symbol,
                crate::dump::dump_function(func)
            );
        }
    }
}
