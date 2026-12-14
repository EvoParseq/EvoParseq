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
fn set_enabled(profile: &Profile, enabled: bool) -> Result<()> {
    if enabled {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(marker(profile))
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    } else {
        match std::fs::remove_file(marker(profile)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
pub enum Role {
    Media,
    Broker,
}
impl Role {
    fn filename(&self) -> &'static str {
        match self {
            Self::Media => "host-connection.jsonl",
            Self::Broker => "host-service.jsonl",
        }
    }
}
pub fn start(profile: &Profile, role: Role) -> Result<Option<crate::event_log::Guard>> {
    if !marker(profile).try_exists()? {
        return Ok(None);
    }
    crate::event_log::initialize(profile.root.join(role.filename()), false)?;
    let guard = crate::event_log::Guard;
    crate::event_log::configure(true)?;
    crate::connection_log::install()?;
    Ok(Some(guard))
}
#[cfg(test)]
mod tests {
    use super::*;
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
