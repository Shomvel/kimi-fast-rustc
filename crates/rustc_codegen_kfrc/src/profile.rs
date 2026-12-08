//! Optional whole-backend user-mode instruction profiling (`KFRC_PROFILE_TOTAL`).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

// Both backends use exactly the same independently validated Linux counter.
// Keeping one source avoids diverging inheritance or thread enumeration rules.
#[path = "../../rustc_codegen_llvm_profile/src/counter.rs"]
mod inherited_counter;

pub(crate) fn json_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            ch if ch.is_control() => {
                use std::fmt::Write;
                let _ = write!(escaped, "\\u{:04x}", ch as u32);
            }
            ch => escaped.push(ch),
        }
    }
    escaped.push('"');
    escaped
}

/// Whole backend entry-to-join window, including collector and MIR conversion.
pub struct TotalMeasurement {
    output: File,
    path: PathBuf,
    symbol: String,
    counter: Option<std::io::Result<inherited_counter::Window>>,
}

/// Start before collecting or converting codegen items. The caller must finish
/// after `join_codegen` and before linking.
pub fn start_total(symbol: &str) -> Option<TotalMeasurement> {
    let path = PathBuf::from(std::env::var_os("KFRC_PROFILE_TOTAL")?);
    let output = match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(output) => output,
        Err(error) => {
            eprintln!(
                "kfrc total profile: cannot open {}: {error}",
                path.display()
            );
            return None;
        }
    };
    Some(TotalMeasurement {
        output,
        path,
        symbol: symbol.into(),
        counter: Some(inherited_counter::Window::start()),
    })
}

impl TotalMeasurement {
    pub fn finish(mut self) {
        let measurement = self
            .counter
            .take()
            .expect("total counter finished once")
            .and_then(inherited_counter::Window::finish);
        let base = format!(
            "\"backend\":\"kfrc\",\"stage\":\"codegen_crate_through_join\",\"symbol\":{},\"pid\":{},\"scope\":\"initial_process_threads_and_descendants_user_instructions\",\"includes_collector_and_mir_conversion\":true,\"nested_stage_windows\":false",
            json_string(&self.symbol),
            std::process::id(),
        );
        let line = match measurement {
            Ok(value) => {
                let roots = value.roots.iter().map(|root| format!(
                    "{{\"tid\":{},\"instructions\":{},\"time_enabled_ns\":{},\"time_running_ns\":{}}}",
                    root.tid, root.instructions, root.enabled_ns, root.running_ns,
                )).collect::<Vec<_>>().join(",");
                format!(
                    "{{{base},\"status\":\"ok\",\"instructions\":{},\"elapsed_ns\":{},\"roots\":[{roots}]}}\n",
                    value.instructions, value.elapsed_ns
                )
            }
            Err(error) => format!(
                "{{{base},\"status\":\"unavailable\",\"error\":{}}}\n",
                json_string(&error.to_string())
            ),
        };
        if let Err(error) = self.output.write_all(line.as_bytes()) {
            eprintln!(
                "kfrc total profile: cannot write {}: {error}",
                self.path.display()
            );
        }
    }
}

impl Drop for TotalMeasurement {
    fn drop(&mut self) {
        if self.counter.take().is_some() {
            let line = format!(
                "{{\"backend\":\"kfrc\",\"stage\":\"codegen_crate_through_join\",\"symbol\":{},\"status\":\"aborted\",\"error\":\"backend did not finish join_codegen\"}}\n",
                json_string(&self.symbol),
            );
            if let Err(error) = self.output.write_all(line.as_bytes()) {
                eprintln!(
                    "kfrc total profile: cannot write {}: {error}",
                    self.path.display()
                );
            }
        }
    }
}
