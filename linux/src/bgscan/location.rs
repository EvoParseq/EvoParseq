//! Read-only capability probe. Only the Wi-Fi helper can pause location.
use super::{Journal, LIMIT, log};
use anyhow::{Result, ensure};
use std::{
    fs::File,
    io::{Read, Seek, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

const KEY: &str = "/org/gnome/system/location/enabled";
const CLI: &str = "/app/libexec/evoparseq-dconf";
const UNDO: &str = "location-undo";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Value {
    Default,
    Enabled,
    Disabled,
}

fn parse(bytes: &[u8]) -> Result<Value> {
    match bytes {
        b"true\n" => Ok(Value::Enabled),
        b"false\n" => Ok(Value::Disabled),
        b"" => Ok(Value::Default),
        _ => anyhow::bail!("Unexpected location setting"),
    }
}

fn desktop(names: &str) -> bool {
    names
        .split(':')
        .any(|s| s.eq_ignore_ascii_case("gnome") || s.eq_ignore_ascii_case("zorin"))
}

struct Dconf {
    config: PathBuf,
    cli: PathBuf,
}

async fn present(conn: zbus::Connection, name: &str) -> Result<bool> {
    let proxy = zbus::fdo::DBusProxy::new(&conn).await?;
    if proxy.name_has_owner(name.try_into()?).await? {
        return Ok(true);
    }
    Ok(proxy
        .list_activatable_names()
        .await?
        .iter()
        .any(|entry| entry.as_str() == name))
}

fn verified(value: Option<Value>) -> bool {
    matches!(value, Some(Value::Enabled | Value::Disabled))
}

pub(super) async fn available() -> bool {
    // Neither check starts the services or requests coordinates.
    let geo = async {
        present(
            zbus::Connection::system().await?,
            "org.freedesktop.GeoClue2",
        )
        .await
    };
    if !matches!(tokio::time::timeout(LIMIT, geo).await, Ok(Ok(true))) {
        return false;
    }
    let writer = async { present(zbus::Connection::session().await?, "ca.desrt.dconf").await };
    if !matches!(tokio::time::timeout(LIMIT, writer).await, Ok(Ok(true))) {
        return false;
    }
    let setting = tokio::task::spawn_blocking(|| Dconf::detect()?.read().ok())
        .await
        .ok()
        .flatten();
    verified(setting)
}

impl Dconf {
    fn detect() -> Option<Self> {
        if !Path::new("/.flatpak-info").exists()
            || !Path::new(CLI).is_file()
            || !desktop(&std::env::var("XDG_CURRENT_DESKTOP").ok()?)
        {
            return None;
        }
        let config = PathBuf::from(std::env::var_os("HOME")?).join(".config");
        File::open(config.join("dconf/user")).ok()?;
        Some(Self {
            config,
            cli: CLI.into(),
        })
    }

    fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        let result = Command::new("/usr/bin/timeout")
            .args(["-k", "1", "2"])
            .arg(&self.cli)
            .args(args)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("DCONF_PROFILE", "/app/libexec/evoparseq-dconf-profile")
            .stdin(Stdio::null())
            .output()?;
        ensure!(
            result.status.success() && result.stderr.is_empty(),
            "dconf unavailable"
        );
        Ok(result.stdout)
    }
}

trait Preference {
    fn read(&self) -> Result<Value>;
    fn set(&self, value: Value) -> Result<()>;
    fn revision(&self) -> Result<[u8; 16]>;
}

impl Preference for Dconf {
    fn revision(&self) -> Result<[u8; 16]> {
        let db = self.config.join("dconf/user").metadata()?;
        let mut stamp = [0; 16];
        stamp[..8].copy_from_slice(&db.ctime().to_le_bytes());
        stamp[8..].copy_from_slice(&db.ctime_nsec().to_le_bytes());
        Ok(stamp)
    }
    fn read(&self) -> Result<Value> {
        parse(&self.run(&["read", KEY])?)
    }

    fn set(&self, value: Value) -> Result<()> {
        match value {
            Value::Default => anyhow::bail!("Cannot write an unverified key"),
            Value::Enabled => self.run(&["write", KEY, "true"])?,
            Value::Disabled => self.run(&["write", KEY, "false"])?,
        };
        Ok(())
    }
}

struct Lease<P> {
    file: File,
    pref: P,
}

impl<P: Preference> Lease<P> {
    fn open(path: &Path, pref: P) -> Result<Self> {
        Ok(Self {
            file: Journal::lock_file(path)?,
            pref,
        })
    }

    fn restore(&mut self) -> Result<u8> {
        self.file.rewind()?;
        let mut record = [0; 17];
        let len = self.file.metadata()?.len();
        if len == 0 {
            return Ok(b'-');
        }
        if len < 17 {
            // A partial record cannot establish who disabled location.
            self.file.set_len(0)?;
            self.file.sync_data()?;
            return Ok(b'I');
        }
        ensure!(len == 17, "Incomplete location undo");
        self.file.read_exact(&mut record)?;
        ensure!(record[0] == b'T', "Invalid location undo");
        let outcome =
            if self.pref.read()? == Value::Disabled && self.pref.revision()? == record[1..] {
                self.pref.set(Value::Enabled)?;
                ensure!(
                    self.pref.read()? == Value::Enabled,
                    "Location restore unconfirmed"
                );
                b'R'
            } else {
                b'P'
            };
        self.file.set_len(0)?;
        self.file.sync_data()?;
        Ok(outcome)
    }

    fn begin(&mut self) -> Result<bool> {
        if self.restore()? == b'I' {
            // Only happens if the helper wins the startup recovery lock.
            let _ = std::io::stdout().write_all(b"I");
        }
        let previous = self.pref.read()?;
        match previous {
            Value::Disabled => return Ok(false),
            Value::Default => anyhow::bail!("Unverified location key"),
            Value::Enabled => (),
        }
        if self.pref.read()? != previous {
            anyhow::bail!("Location changed during preparation");
        }
        self.file.rewind()?;
        self.file.write_all(b"?")?;
        self.file.sync_data()?;
        if let Err(error) = self.apply() {
            // Even a failed command could have reached the dconf writer.
            if self.pref.read()? == Value::Disabled {
                self.pref.set(previous)?;
                ensure!(self.pref.read()? == previous, "Rollback unconfirmed");
            }
            self.file.set_len(0)?;
            return Err(error);
        }
        Ok(true)
    }

    fn apply(&mut self) -> Result<()> {
        self.pref.set(Value::Disabled)?;
        let stamp = self.pref.revision()?;
        ensure!(self.pref.read()? == Value::Disabled, "Pause unconfirmed");
        // Only a confirmed override may re-enable location after a crash.
        // If dconf was rewritten again, preserve the newer user choice.
        self.record(stamp)
    }

    fn record(&mut self, stamp: [u8; 16]) -> Result<()> {
        self.file.rewind()?;
        let mut data = [b'T'; 17];
        data[1..].copy_from_slice(&stamp);
        self.file.write_all(&data)?;
        self.file.sync_data()?;
        Ok(())
    }
}

pub(super) struct Pause(Lease<Dconf>);

impl Drop for Pause {
    fn drop(&mut self) {
        let result = self.0.restore().unwrap_or(b'E');
        let _ = std::io::stdout().write_all(&[result]);
    }
}

pub(super) async fn pause() -> Option<Pause> {
    // The test harness calls the wireless backends directly with isolated
    // buses. Only the separate Flatpak guard command may change the desktop.
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new(super::COMMAND)) {
        return None;
    }
    if !available().await {
        let _ = std::io::stdout().write_all(b"U");
        return None;
    }
    tokio::task::spawn_blocking(start).await.ok().flatten()
}

fn start() -> Option<Pause> {
    let open = || {
        let path = super::path().ok()?.with_file_name(UNDO);
        Lease::open(&path, Dconf::detect()?).ok()
    };
    let result = if let Some(mut lease) = open() {
        match lease.begin() {
            Ok(true) => return Some(Pause(lease)),
            Ok(false) => b'D',
            Err(_) if lease.restore().is_err() => b'E',
            Err(_) => b'F',
        }
    } else {
        b'U'
    };
    let _ = std::io::stdout().write_all(&[result]);
    None
}

fn label(code: u8) -> &'static str {
    match code {
        b'R' => "location_paused_and_restored",
        b'P' => "location_change_preserved",
        b'I' => "location_restore_skipped_unverified_write",
        b'D' => "location_already_disabled",
        b'E' => "location_restore_pending",
        b'F' => "location_pause_failed",
        _ => "location_unavailable",
    }
}

pub(super) fn report(child: &mut Child) {
    if let Some(mut pipe) = child.stdout.take() {
        let mut code = [0];
        if pipe.read_exact(&mut code).is_ok() {
            log(label(code[0]));
            if code[0] == b'I' && pipe.read_exact(&mut code).is_ok() {
                log(label(code[0]));
            }
        }
    }
}

pub(super) fn recover_pending(wifi: &Path) {
    let path = wifi.with_file_name(UNDO);
    if path.metadata().is_ok_and(|m| m.len() > 0) {
        let _ = std::thread::Builder::new()
            .name("location-restore".into())
            .spawn(move || {
                if let Some(pref) = Dconf::detect()
                    && let Ok(mut lease) = Lease::open(&path, pref)
                {
                    match lease.restore() {
                        Ok(b'R') => log("location_recovered"),
                        Ok(code @ (b'I' | b'P')) => log(label(code)),
                        Ok(b'-') => (),
                        _ => log("location_recovery_unconfirmed"),
                    }
                } else {
                    log("location_restore_pending");
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Mock {
        value: Cell<Value>,
        fail: Cell<bool>,
        writes: Cell<usize>,
    }

    impl Preference for &Mock {
        fn revision(&self) -> Result<[u8; 16]> {
            Ok((self.writes.get() as u128).to_le_bytes())
        }
        fn read(&self) -> Result<Value> {
            Ok(self.value.get())
        }

        fn set(&self, value: Value) -> Result<()> {
            self.writes.set(self.writes.get() + 1);
            self.value.set(value);
            ensure!(!self.fail.get(), "Lost reply");
            Ok(())
        }
    }

    fn mock(value: Value) -> Mock {
        Mock {
            value: Cell::new(value),
            fail: Cell::new(false),
            writes: Cell::new(0),
        }
    }

    #[test]
    fn exact_user_override_survives_helper_loss() {
        for original in [Value::Enabled, Value::Disabled] {
            let path = super::super::tests::scratch("location");
            let pref = mock(original);
            let mut first = Lease::open(&path, &pref).unwrap();
            assert_ne!(first.begin().unwrap(), original == Value::Disabled);
            assert_eq!(pref.value.get(), Value::Disabled);
            assert!(Lease::open(&path, &pref).is_err());
            drop(first);
            // A concurrent test spawning a process can briefly hold the
            // inherited descriptor between fork and exec, even with CLOEXEC.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            let mut retry = loop {
                match Lease::open(&path, &pref) {
                    Ok(lease) => break lease,
                    Err(error)
                        if matches!(
                            error.downcast_ref::<std::fs::TryLockError>(),
                            Some(std::fs::TryLockError::WouldBlock)
                        ) && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(error) => panic!("Could not reopen recovery file: {error}"),
                }
            };
            let restored = retry.restore().unwrap();
            assert_eq!(
                restored,
                if original == Value::Disabled {
                    b'-'
                } else {
                    b'R'
                }
            );
            assert_eq!(pref.value.get(), original);
            assert_eq!(
                pref.writes.get(),
                if original == Value::Disabled { 0 } else { 2 }
            );
            assert_eq!(retry.restore().unwrap(), b'-');
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn preserve_manual_changes_and_recover_lost_replies() {
        let path = super::super::tests::scratch("location-error");
        let pref = mock(Value::Enabled);
        let mut lease = Lease::open(&path, &pref).unwrap();
        pref.fail.set(true);
        assert!(lease.begin().is_err());
        assert_eq!(pref.value.get(), Value::Enabled);
        pref.fail.set(false);
        // Both replies were lost. Only the intent survived, even though
        // the mock applied the rollback. Recovery must not write again.
        assert_eq!(lease.restore().unwrap(), b'I');
        assert_eq!(pref.writes.get(), 2);
        assert_eq!(lease.restore().unwrap(), b'-');
        assert_eq!(pref.value.get(), Value::Enabled);
        assert!(lease.begin().unwrap());
        pref.value.set(Value::Default);
        assert_eq!(lease.restore().unwrap(), b'P');
        assert_eq!(pref.value.get(), Value::Default);
        std::fs::write(&path, b"T").unwrap();
        assert_eq!(lease.restore().unwrap(), b'I');
        assert_eq!(lease.restore().unwrap(), b'-');
        std::fs::write(&path, [0; 18]).unwrap();
        assert!(lease.begin().is_err());
        assert_eq!(pref.writes.get(), 3);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn interrupted_location_write_is_reported_once_and_never_enables_location() {
        let path = super::super::tests::scratch("location-interrupted");
        let pref = mock(Value::Disabled);
        let mut lease = Lease::open(&path, &pref).unwrap();
        for bytes in [&b"?"[..], b"Tpartial"] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(
                label(lease.restore().unwrap()),
                "location_restore_skipped_unverified_write"
            );
            assert_eq!(lease.restore().unwrap(), b'-');
            assert_eq!(pref.value.get(), Value::Disabled);
            assert_eq!(pref.writes.get(), 0);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn unverified_or_rewritten_settings_cannot_enable_location() {
        let path = super::super::tests::scratch("location-changed");
        let pref = mock(Value::Default);
        let mut lease = Lease::open(&path, &pref).unwrap();
        assert!(lease.begin().is_err());
        assert_eq!(pref.writes.get(), 0);
        pref.value.set(Value::Enabled);
        assert!(lease.begin().unwrap());
        lease.pref.set(Value::Enabled).unwrap();
        lease.pref.set(Value::Disabled).unwrap();
        assert_eq!(lease.restore().unwrap(), b'P');
        assert_eq!(pref.value.get(), Value::Disabled);
        assert!(!verified(None));
        assert!(!verified(Some(Value::Default)));
        assert!(verified(Some(Value::Enabled)));
        assert!(verified(Some(Value::Disabled)));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    #[ignore = "requires a private session bus"]
    fn isolated_linux_location_probe_does_not_activate_missing_services() {
        super::super::run(async {
            let conn = zbus::Connection::session().await?;
            assert!(present(conn.clone(), "org.freedesktop.DBus").await?);
            assert!(!present(conn, "org.example.MissingLocationService").await?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn private_cli_uses_only_the_location_key_and_checks_the_reply() {
        use std::os::unix::fs::PermissionsExt;
        let config = super::super::tests::scratch("dconf");
        let dir = config.join("dconf");
        std::fs::create_dir_all(&dir).unwrap();
        let cli = config.join("stub");
        std::fs::write(
            &cli,
            r#"#!/bin/sh
set -eu
test "$2" = /org/gnome/system/location/enabled
db="$XDG_CONFIG_HOME/dconf/user"
case "$1" in
    read) cat "$db" ;;
    write) echo "$3" > "$db" ;;
    *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let pref = Dconf {
            config: config.clone(),
            cli,
        };
        assert!(pref.revision().is_err());
        assert!(pref.read().is_err());
        assert!(pref.set(Value::Default).is_err());
        pref.set(Value::Enabled).unwrap();
        let mut lease = Lease::open(&config.join(UNDO), pref).unwrap();
        assert!(lease.begin().unwrap());
        assert_eq!(lease.pref.read().unwrap(), Value::Disabled);
        assert_eq!(lease.restore().unwrap(), b'R');
        assert_eq!(lease.pref.read().unwrap(), Value::Enabled);
        std::fs::remove_dir_all(config).unwrap();
    }

    #[test]
    fn only_known_desktops_values_and_static_events() {
        assert!(desktop("ubuntu:GNOME") && desktop("zorin:GNOME") && desktop("Zorin"));
        assert!(!desktop("KDE") && !desktop("gnome-x"));
        assert_eq!(parse(b"true\n").unwrap(), Value::Enabled);
        assert_eq!(parse(b"false\n").unwrap(), Value::Disabled);
        assert_eq!(parse(b"").unwrap(), Value::Default);
        assert!(parse(b"unexpected").is_err());
        for &code in b"RPDFEU" {
            assert!(label(code).starts_with("location_"));
        }
    }
}
