//! Elevated MSI actions. Windows Installer owns files, service registration and
//! shortcuts; these actions preserve the private profile and existing owner.
use super::{
    controller::{read_limited, Policy},
    firewall, ipc, platform, service,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

const STATE: &str = "install-transaction.json";
pub(crate) const PROGRAM_ACL: &str =
    "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;BU)";
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Before {
    policy_existed: bool,
    automatic: Option<bool>,
    running: bool,
    firewall_existed: bool,
}

fn preserve_policy(root: &Path, owner: &str) -> Result<bool> {
    let path = root.join("control.json");
    if path.try_exists()? {
        let policy: Policy = read_limited(&path)?;
        policy.validate()?;
        ipc::validate_owner(&policy.owner)?;
        return Ok(true);
    }
    ipc::validate_owner(owner)?;
    platform::atomic_json(
        &path,
        &Policy {
            version: 1,
            owner: owner.to_owned(),
            connect: true,
        },
    )?;
    Ok(false)
}

/// No caller-supplied paths or executables are accepted by the elevated actions.
pub fn run(action: &str, owner: Option<&str>) -> Result<()> {
    if action == "driver-status" {
        return super::drivers::status();
    }
    if action == "driver-prompt" {
        return super::drivers::prompt();
    }
    if matches!(action, "drivers" | "drivers-quiet") {
        return super::drivers::install(action == "drivers-quiet");
    }
    ensure!(
        matches!(
            action,
            "prepare" | "configure" | "rollback" | "commit" | "remove-rule" | "purge"
        ),
        "Unknown installer action"
    );
    let executable = platform::installed_executable()?;
    let directory = executable
        .parent()
        .context("Missing installation directory")?;
    let profile = platform::system_profile()?;
    // Reject writable/reparse destinations before trusting any previous state.
    let _program = if matches!(action, "prepare" | "configure") {
        Some(platform::protected_directory(directory, PROGRAM_ACL)?)
    } else {
        None
    };
    let private = platform::protected_directory(&profile.root, platform::PRIVATE_ACL)?;
    match action {
        "prepare" => {
            let automatic = service::installer_startup()?;
            let running = automatic.is_some() && service::installer_running()?;
            let firewall_existed = firewall::installed(&executable)?;
            let policy_existed = profile.root.join("control.json").try_exists()?;
            // Persist rollback intent before creating a new policy.
            platform::atomic_json(
                &profile.root.join(STATE),
                &Before {
                    policy_existed,
                    automatic,
                    running,
                    firewall_existed,
                },
            )?;
            preserve_policy(&profile.root, owner.context("Missing installer user SID")?)?;
        }
        "configure" => {
            let before: Before = read_limited(&profile.root.join(STATE))?;
            let policy: Policy = read_limited(&profile.root.join("control.json"))?;
            policy.validate()?;
            service::installer_configure(&policy.owner, before.automatic.unwrap_or(true))?;
            firewall::Installation::new(&executable)?.commit();
        }
        "rollback" => {
            if profile.root.join(STATE).try_exists()? {
                let before: Before = read_limited(&profile.root.join(STATE))?;
                if before.firewall_existed {
                    firewall::Installation::new(&executable)?.commit();
                } else {
                    firewall::uninstall(&executable)?;
                }
                if let Some(automatic) = before.automatic {
                    let policy: Policy = read_limited(&profile.root.join("control.json"))?;
                    if service::installer_startup()?.is_some() {
                        service::installer_configure(&policy.owner, automatic)?;
                        if before.running {
                            service::start()?;
                        }
                    }
                }
                if !before.policy_existed {
                    remove_if_present(&profile.root.join("control.json"))?;
                }
                remove_if_present(&profile.root.join(STATE))?;
            }
        }
        "commit" => remove_if_present(&profile.root.join(STATE))?,
        "remove-rule" => firewall::uninstall(&executable)?,
        "purge" => {
            super::drivers::uninstall()?;
            purge_files(&profile.root)?;
            drop(private);
            std::fs::remove_dir(&profile.root)?;
        }
        _ => unreachable!(),
    }
    Ok(())
}
fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
/// Flat host-owned private directory only. Never traverse a link or subdirectory.
fn purge_files(root: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let entries: Vec<_> = std::fs::read_dir(root)?
        .take(1025)
        .collect::<std::io::Result<_>>()?;
    ensure!(
        entries.len() <= 1024,
        "Unexpected number of host profile entries"
    );
    for entry in &entries {
        let metadata = std::fs::symlink_metadata(entry.path())?;
        ensure!(
            metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "Host profile contains a directory/reparse point; refusing recursive removal"
        );
    }
    for entry in entries {
        std::fs::remove_file(entry.path())?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn root() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "evo-installer-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        root
    }
    #[test]
    fn upgrade_preserves_policy_pairing_and_logs_byte_for_byte() {
        let root = root();
        let owner = ipc::current_sid().unwrap();
        assert!(!preserve_policy(&root, &owner).unwrap());
        let policy = Policy {
            version: 1,
            owner,
            connect: false,
        };
        platform::atomic_json(&root.join("control.json"), &policy).unwrap();
        for name in [
            "host-identity-p384.dpapi",
            "host-settings.json",
            "host-connection.jsonl",
            "host-service.jsonl",
        ] {
            std::fs::write(root.join(name), name.as_bytes()).unwrap();
        }
        let before: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| {
                let p = e.unwrap().path();
                (p.clone(), std::fs::read(p).unwrap())
            })
            .collect();
        // Upgrade preserves the original controller, even if another admin installs it.
        assert!(preserve_policy(&root, "not-used-for-existing-profile").unwrap());
        for (path, bytes) in before {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
        purge_files(&root).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
    #[test]
    fn invalid_policy_is_not_replaced_and_purge_validates_every_entry_before_deleting() {
        let root = root();
        assert!(preserve_policy(&root, "invalid-sid").is_err());
        std::fs::write(root.join("control.json"), b"malformed").unwrap();
        assert!(preserve_policy(&root, &ipc::current_sid().unwrap()).is_err());
        assert_eq!(
            std::fs::read(root.join("control.json")).unwrap(),
            b"malformed"
        );
        std::fs::create_dir(root.join("unexpected")).unwrap();
        assert!(purge_files(&root).is_err());
        assert!(root.join("control.json").exists());
        std::fs::remove_dir(root.join("unexpected")).unwrap();
        purge_files(&root).unwrap();
        remove_if_present(&root.join("absent")).unwrap();
        assert!(remove_if_present(&root).is_err());
        std::fs::remove_dir(root).unwrap();
    }
}
