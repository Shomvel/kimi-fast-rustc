//! Process-wide immutable shell configuration, parsed once per compilation.
//!
//! Centralizes the shell's `KFRC_*` environment switches so hot per-function
//! paths never call `std::env::var` repeatedly.
use std::sync::OnceLock;

#[derive(Debug)]
pub(crate) struct Config {
    pub optimize: bool,
    pub inline: bool,
    pub dump_body: bool,
    pub phase_timings: bool,
}

impl Config {
    fn from_env() -> Self {
        let enabled = |name: &str| std::env::var(name).as_deref() != Ok("0");
        let is_set = |name: &str| std::env::var_os(name).is_some();
        Self {
            optimize: enabled("KFRC_OPTIMIZE"),
            inline: enabled("KFRC_INLINE"),
            dump_body: is_set("KFRC_DUMP_BODY"),
            phase_timings: is_set("KFRC_PHASE_TIMINGS"),
        }
    }
}

pub(crate) fn get() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(Config::from_env)
}
