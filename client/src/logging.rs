//! Lazy access to the existing process-wide bounded logger. The GUI owns the
//! initialization flag, so no additional logger, writer or global is introduced.
#[cfg(windows)]
#[path = "load_windows.rs"]
pub(crate) mod load;
pub fn configure(
    path: &std::path::Path,
    enable: bool,
    initialized: &mut bool,
) -> anyhow::Result<()> {
    if enable && !*initialized {
        #[cfg(windows)]
        crate::event_log::initialize_with(path.to_path_buf(), true, load::enrich)?;
        #[cfg(not(windows))]
        crate::event_log::initialize(path.to_path_buf(), true)?;
        *initialized = true;
        Ok(())
    } else {
        crate::event_log::configure(enable)
    }
}
#[cfg(test)]
mod toggle_tests {
    #[test]
    fn gui_toggle_is_lazy_persistent_and_keeps_disabled_records_out_of_the_file() {
        const MARKER: &str = "EVOPARSEQ_LOG_TOGGLE_FIXTURE";
        if let Some(path) = std::env::var_os(MARKER) {
            let path = std::path::PathBuf::from(path);
            let mut initialized = false;
            super::configure(&path, false, &mut initialized).unwrap();
            assert!(!initialized);
            assert!(!path.exists());
            assert!(super::configure(&path.join("missing"), true, &mut initialized).is_err());
            super::configure(&path, true, &mut initialized).unwrap();
            let _guard = crate::event_log::Guard;
            crate::event_log::record("INFO", "before_toggle", serde_json::json!({}));
            super::configure(&path, false, &mut initialized).unwrap();
            assert!(!crate::event_log::enabled());
            crate::event_log::record("INFO", "must_not_be_written", serde_json::json!({}));
            super::configure(&path, true, &mut initialized).unwrap();
            assert!(crate::event_log::enabled());
            crate::event_log::record("INFO", "after_toggle", serde_json::json!({}));
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "evoparseq-log-toggle-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("events.jsonl");
        let module = module_path!().split_once("::").unwrap().1;
        let result=std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact",&format!("{module}::gui_toggle_is_lazy_persistent_and_keeps_disabled_records_out_of_the_file"),"--test-threads=1"])
            .env(MARKER,&path).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let log = std::fs::read_to_string(&path).unwrap();
        for expected in [
            "before_toggle",
            "logging_disabled",
            "logging_enabled",
            "after_toggle",
            "application_stopped",
        ] {
            assert!(log.contains(expected));
        }
        assert!(!log.contains("must_not_be_written"));
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
