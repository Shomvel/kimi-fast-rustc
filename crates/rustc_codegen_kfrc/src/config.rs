//! Process-wide immutable shell configuration, parsed once per compilation.
//!
//! Centralizes all `KFRC_*` and `CARGO_MAKEFLAGS` environment switches so hot
//! per-function paths never call `std::env::var` repeatedly.
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Debug)]
pub(crate) struct Config {
    pub optimize_override: Option<bool>,
    pub inline_override: Option<bool>,
    pub dump_body: bool,
    pub phase_timings: bool,
    pub in_server: bool,
    pub under_jobserver: bool,
    pub cargo_makeflags_has_jobserver: bool,
    pub gap_survey: Option<PathBuf>,
    pub inmem_lto: Option<String>,
    pub inmem_lazy_libs: bool,
    pub legacy_scalar_abi: bool,
    pub codegen_threads: Option<Result<OsString, ()>>,
    pub profile_total: Option<PathBuf>,
}

impl Config {
    fn from_env() -> Self {
        let opt_override = |name: &str| std::env::var(name).ok().map(|v| v != "0");
        let is_set = |name: &str| std::env::var_os(name).is_some();
        let cargo_makeflags = std::env::var("CARGO_MAKEFLAGS").ok();
        let codegen_threads = match std::env::var("KFRC_CODEGEN_THREADS") {
            Err(std::env::VarError::NotPresent) => None,
            Ok(v) => Some(Ok(OsString::from(v))),
            Err(std::env::VarError::NotUnicode(_)) => Some(Err(())),
        };
        Self {
            optimize_override: opt_override("KFRC_OPTIMIZE"),
            inline_override: opt_override("KFRC_INLINE"),
            dump_body: is_set("KFRC_DUMP_BODY"),
            phase_timings: is_set("KFRC_PHASE_TIMINGS"),
            in_server: is_set("KFRC_SERVER_ACTIVE"),
            under_jobserver: std::env::var_os("CARGO_MAKEFLAGS").is_some(),
            cargo_makeflags_has_jobserver: cargo_makeflags
                .as_deref()
                .is_some_and(|v| v.contains("jobserver")),
            gap_survey: std::env::var_os("KFRC_GAP_SURVEY").map(PathBuf::from),
            inmem_lto: std::env::var("KFRC_INMEM_LTO").ok(),
            inmem_lazy_libs: matches!(
                std::env::var("KFRC_INMEM_LAZY_LIBS").ok().as_deref(),
                Some("1" | "true" | "TRUE")
            ),
            legacy_scalar_abi: std::env::var_os("KFRC_SCALAR_ABI")
                .is_some_and(|value| value == "legacy"),
            codegen_threads,
            profile_total: std::env::var_os("KFRC_PROFILE_TOTAL").map(PathBuf::from),
        }
    }
}

pub(crate) fn get() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(Config::from_env)
}
