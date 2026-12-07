//! Process-wide immutable shell configuration, parsed once per compilation.
//!
//! Centralizes the shell's `KFRC_*` environment switches so hot per-function
//! paths (`prepare_graph`, `compile_function`, `profile::measure`, CGSCC) never
//! call `std::env::var` repeatedly.
use std::sync::OnceLock;

#[derive(Debug)]
pub(crate) struct InterpretRequest {
    pub pattern: String,
    pub arguments: Vec<u64>,
}

#[derive(Debug)]
pub(crate) struct Config {
    pub use_cfg_backend: bool,
    pub optimize: bool,
    pub inline: bool,
    pub cgscc: bool,
    pub argument_promotion: bool,
    pub conditional_returns: bool,
    pub function_attrs: bool,
    pub tail_recursion: bool,
    pub layout_clone: bool,
    pub dump_body: bool,
    pub dump_graph: bool,
    pub specialization_stats: bool,
    pub cgscc_stats: bool,
    pub byte_ladders_stats: bool,
    pub permission_stats: bool,
    pub profile_total: bool,
    pub phase_timings: bool,
    pub interpret: Option<InterpretRequest>,
}

impl Config {
    fn from_env() -> Self {
        let enabled = |name: &str| std::env::var(name).as_deref() != Ok("0");
        let is_set = |name: &str| std::env::var_os(name).is_some();
        let interpret = std::env::var("KFRC_INTERPRET").ok().and_then(|request| {
            let (pattern, arguments) = request.split_once('=')?;
            let arguments = arguments
                .split(',')
                .filter(|text| !text.is_empty())
                .map(|text| {
                    text.trim()
                        .parse::<i128>()
                        .map(|value| value as u64)
                        .unwrap_or(0)
                })
                .collect();
            Some(InterpretRequest {
                pattern: pattern.to_owned(),
                arguments,
            })
        });
        Self {
            use_cfg_backend: std::env::var("KFRC_BACKEND").as_deref() == Ok("cfg"),
            optimize: enabled("KFRC_OPTIMIZE"),
            inline: enabled("KFRC_INLINE"),
            cgscc: enabled("KFRC_CGSCC"),
            argument_promotion: enabled("KFRC_ARGUMENT_PROMOTION"),
            conditional_returns: enabled("KFRC_CONDITIONAL_RETURNS"),
            function_attrs: enabled("KFRC_FUNCTION_ATTRS"),
            tail_recursion: enabled("KFRC_TAIL_RECURSION"),
            layout_clone: std::env::var("KFRC_LAYOUT_CLONE").as_deref() == Ok("1"),
            dump_body: is_set("KFRC_DUMP_BODY"),
            dump_graph: is_set("KFRC_DUMP_GRAPH"),
            specialization_stats: is_set("KFRC_SPECIALIZATION_STATS"),
            cgscc_stats: is_set("KFRC_CGSCC_STATS"),
            byte_ladders_stats: is_set("KFRC_LAYOUT_BYTE_LADDERS_STATS"),
            permission_stats: is_set("KFRC_PERMISSION_STATS"),
            profile_total: is_set("KFRC_PROFILE_TOTAL"),
            phase_timings: is_set("KFRC_PHASE_TIMINGS"),
            interpret,
        }
    }

    pub(crate) fn verbose_stats(&self) -> bool {
        self.specialization_stats || self.dump_graph
    }

    pub(crate) fn cgscc_diagnostics(&self) -> bool {
        self.cgscc_stats || self.specialization_stats || self.dump_graph
    }
}

pub(crate) fn get() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(Config::from_env)
}
