//! Explicit service diagnostic opt-in, using the existing bounded client sink.
use super::lifecycle::Profile;
use anyhow::Result;
pub fn configure(enabled: bool) -> Result<()> {
    let profile = super::platform::system_profile()?;
    anyhow::ensure!(
        profile.settings().is_file(),
        "Install and pair the host service first"
    );
    let _private =
        super::platform::protected_directory(&profile.root, super::platform::PRIVATE_ACL)?;
    set_enabled(&profile, enabled)
}
fn marker(profile: &Profile) -> std::path::PathBuf {
    profile.root.join("diagnostics.enabled")
}
pub(super) fn enabled(profile: &Profile) -> std::io::Result<bool> {
    marker(profile).try_exists()
}
pub(super) fn set_enabled(profile: &Profile, enabled: bool) -> Result<()> {
    set_marker(&marker(profile), enabled)
}
pub(super) fn set_marker(path: &std::path::Path, enabled: bool) -> Result<()> {
    if enabled {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    } else {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
#[derive(Clone, Copy)]
pub enum Role {
    Media,
    Broker,
}
impl Role {
    pub(super) fn filename(&self) -> &'static str {
        match self {
            Self::Media => "host-connection.jsonl",
            Self::Broker => "host-service.jsonl",
        }
    }
}
pub fn start(profile: &Profile, role: Role) -> Result<Option<crate::event_log::Guard>> {
    if !enabled(profile)? {
        return Ok(None);
    }
    // The global hook is installed once, before the writer can be enabled.
    // Retry a failed file open without trying to replace the process logger.
    static HOOK: std::sync::OnceLock<Result<()>> = std::sync::OnceLock::new();
    if let Err(error) = HOOK.get_or_init(crate::connection_log::install) {
        anyhow::bail!("Cannot install host diagnostic logger: {error}");
    }
    crate::event_log::initialize(profile.root.join(role.filename()), true)?;
    Ok(Some(crate::event_log::Guard))
}
// Reuse the broker and observation loops. No file queries on media threads.
pub(super) fn refresh(profile: &Profile, role: Role, guard: &mut Option<crate::event_log::Guard>) {
    let Ok(requested) = enabled(profile) else {
        return;
    };
    if requested == crate::event_log::enabled() {
        return;
    }
    if guard.is_some() {
        let _ = crate::event_log::configure(requested);
    } else if requested {
        *guard = start(profile, role).ok().flatten();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn live_toggle_reuses_writer_across_disabled_period() {
        const MARKER: &str = "EVOPARSEQ_LOG_CONTROL_TEST";
        if let Some(path) = std::env::var_os(MARKER) {
            let profile = Profile { root: path.into() };
            let mut guard = None;
            set_enabled(&profile, true).unwrap();
            let log_path = profile.root.join(Role::Media.filename());
            std::fs::create_dir(&log_path).unwrap();
            assert!(start(&profile, Role::Media).is_err());
            assert!(!crate::event_log::enabled());
            std::fs::remove_dir(&log_path).unwrap();
            for (on, label) in [
                (true, "first_sample"),
                (false, "disabled_sample"),
                (true, "second_sample"),
            ] {
                set_enabled(&profile, on).unwrap();
                refresh(&profile, Role::Media, &mut guard);
                assert_eq!(crate::event_log::enabled(), on);
                let unreadable = Profile {
                    root: profile.root.join("invalid\0profile"),
                };
                assert!(enabled(&unreadable).is_err());
                refresh(&unreadable, Role::Media, &mut guard);
                assert_eq!(crate::event_log::enabled(), on);
                crate::event_log::record("INFO", label, serde_json::json!({}));
            }
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "evoparseq-toggle-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::live_toggle_reuses_writer_across_disabled_period"),
                "--test-threads=1",
            ])
            .env(MARKER, &root)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let text = std::fs::read_to_string(root.join(Role::Media.filename())).unwrap();
        assert!(text.contains("first_sample") && text.contains("second_sample"));
        assert!(!text.contains("disabled_sample"));
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn diagnostics_are_opt_in_and_disabling_retains_pairing_and_logs() {
        let root = std::env::temp_dir().join(format!(
            "evoparseq-host-logging-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let profile = Profile { root: root.clone() };
        assert!(start(&profile, Role::Media).unwrap().is_none());
        assert!(!root.join("host-connection.jsonl").exists());
        assert_eq!(Role::Media.filename(), "host-connection.jsonl");
        assert_eq!(Role::Broker.filename(), "host-service.jsonl");
        assert!(start(&profile, Role::Broker).unwrap().is_none());
        std::fs::write(profile.settings(), b"isolated pairing fixture").unwrap();
        std::fs::write(
            root.join("host-connection.jsonl"),
            b"retained diagnostic fixture",
        )
        .unwrap();
        set_enabled(&profile, true).unwrap();
        set_enabled(&profile, true).unwrap();
        assert!(marker(&profile).exists());
        set_enabled(&profile, false).unwrap();
        set_enabled(&profile, false).unwrap();
        assert!(!marker(&profile).exists());
        assert_eq!(
            std::fs::read(profile.settings()).unwrap(),
            b"isolated pairing fixture"
        );
        assert_eq!(
            std::fs::read(root.join("host-connection.jsonl")).unwrap(),
            b"retained diagnostic fixture"
        );
        let missing = Profile {
            root: root.join("missing"),
        };
        assert!(set_enabled(&missing, true).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
