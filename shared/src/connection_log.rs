//! Only controlled EvoParseq setup metadata enters the existing bounded sink.
//! Upstream transport logs may contain credentials/addresses and are excluded.
use anyhow::{anyhow, Result};
use log::{Level, LevelFilter, Log, Metadata, Record};

struct Writer;
static WRITER: Writer = Writer;

fn allowed(metadata: &Metadata<'_>) -> bool {
    metadata.target() == evoparseq_core::diagnostics::TARGET && metadata.level() <= Level::Info
}
fn entry(record: &Record<'_>) -> Option<serde_json::Value> {
    allowed(record.metadata()).then(|| serde_json::json!({"message":record.args().to_string()}))
}
impl Log for Writer {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        allowed(metadata) && crate::event_log::enabled()
    }
    fn log(&self, record: &Record<'_>) {
        if !crate::event_log::enabled() {
            return;
        }
        if let Some(details) = entry(record) {
            crate::event_log::record(
                record.level().as_str(),
                "experimental_connection_step",
                details,
            );
        }
    }
    fn flush(&self) {
        // This adapter owns no buffer. The scoped event_log::Guard drains the
        // existing sink before the result/error crosses back to the GUI.
    }
}
pub(super) fn install() -> Result<()> {
    log::set_logger(&WRITER).map_err(|_| anyhow!("A diagnostic logger is already installed"))?;
    log::set_max_level(LevelFilter::Info);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diagnostic_file_flushes_in_an_isolated_process_and_redacts_underlying_errors() {
        const MARKER: &str = "EVOPARSEQ_ISOLATED_DIAGNOSTIC_LOG";
        if let Some(path) = std::env::var_os(MARKER) {
            crate::event_log::initialize(path.into(), true).unwrap();
            let _guard = crate::event_log::Guard;
            install().unwrap();
            assert!(log::log_enabled!(target:evoparseq_core::diagnostics::TARGET, Level::Info));
            crate::event_log::configure(false).unwrap();
            assert!(!log::log_enabled!(target:evoparseq_core::diagnostics::TARGET, Level::Info));
            crate::event_log::configure(true).unwrap();
            assert!(log::log_enabled!(target:evoparseq_core::diagnostics::TARGET, Level::Info));
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let error = runtime
                .block_on(evoparseq_core::diagnostics::step::<()>(
                    "synthetic_stage",
                    async { Err(anyhow!("never-copy-private-fixture")) },
                ))
                .unwrap_err();
            assert!(error.to_string().contains("synthetic_stage"));
            log::error!(target:"dtls","never-copy-private-fixture");
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "evoparseq-diagnostic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("connection.jsonl");
        let module = module_path!().split_once("::").unwrap().1;
        let test = format!("{module}::diagnostic_file_flushes_in_an_isolated_process_and_redacts_underlying_errors");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--test-threads=1"])
            .env(MARKER, &path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("stage=synthetic_stage state=started"));
        assert!(content.contains("stage=synthetic_stage state=failed"));
        assert!(content.contains("application_stopped"));
        assert!(!content.contains("never-copy-private-fixture"));
        for line in content.lines() {
            let _: serde_json::Value = serde_json::from_str(line).unwrap();
        }
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn only_owned_setup_records_are_forwarded_to_the_bounded_log() {
        for target in [
            "webrtc_ice",
            "dtls",
            "nostr",
            "evoparseq.connection.other",
            "",
        ] {
            let record = Record::builder()
                .target(target)
                .level(Level::Error)
                .args(format_args!("private underlying fixture"))
                .build();
            assert!(!WRITER.enabled(record.metadata()));
            assert!(entry(&record).is_none());
            WRITER.log(&record);
        }
        for level in [Level::Error, Level::Warn, Level::Info] {
            let record = Record::builder()
                .target(evoparseq_core::diagnostics::TARGET)
                .level(level)
                .args(format_args!("stage=ice_connect state=started"))
                .build();
            assert!(allowed(record.metadata()));
            assert_eq!(
                WRITER.enabled(record.metadata()),
                crate::event_log::enabled()
            );
            assert_eq!(
                entry(&record).unwrap()["message"],
                "stage=ice_connect state=started"
            );
            WRITER.log(&record);
        }
        for level in [Level::Debug, Level::Trace] {
            let record = Record::builder()
                .target(evoparseq_core::diagnostics::TARGET)
                .level(level)
                .args(format_args!("unused verbose fixture"))
                .build();
            assert!(entry(&record).is_none());
        }
        WRITER.flush();
    }
}
