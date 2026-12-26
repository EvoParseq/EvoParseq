//! A single user preference. Only the Wi-Fi helper runs dconf, after it has
//! acknowledged a Wi-Fi session. Never delay signaling or the media loop.
use super::{Journal, log};
use anyhow::{Result, ensure};
use std::{
    fs::File,
    io::{Read, Seek, Write},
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

struct Dconf(PathBuf);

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
        Some(Self(config))
    }

    fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        let result = Command::new("/usr/bin/timeout")
            .args(["-k", "1", "2", CLI])
            .args(args)
            .env("XDG_CONFIG_HOME", &self.0)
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
}

impl Preference for Dconf {
    fn read(&self) -> Result<Value> {
        parse(&self.run(&["read", KEY])?)
    }

    fn set(&self, value: Value) -> Result<()> {
        match value {
            Value::Default => self.run(&["reset", KEY])?,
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
        let mut record = [0; 2];
        let previous = match self.file.read(&mut record)? {
            0 => return Ok(b'-'),
            1 if record[0] == b'T' => Value::Enabled,
            1 if record[0] == b'D' => Value::Default,
            _ => anyhow::bail!("Invalid location undo"),
        };
        let outcome = if self.pref.read()? == Value::Disabled {
            self.pref.set(previous)?;
            ensure!(
                self.pref.read()? == previous,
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
        self.restore()?;
        let previous = self.pref.read()?;
        let byte = match previous {
            Value::Disabled => return Ok(false),
            Value::Default => b'D',
            Value::Enabled => b'T',
        };
        if self.pref.read()? != previous {
            anyhow::bail!("Location changed during preparation");
        }
        self.file.rewind()?;
        self.file.write_all(&[byte])?;
        self.file.sync_data()?;
        self.pref.set(Value::Disabled)?;
        ensure!(self.pref.read()? == Value::Disabled, "Pause unconfirmed");
        Ok(true)
    }
}

pub(super) struct Pause(Lease<Dconf>);

impl Drop for Pause {
    fn drop(&mut self) {
        let result = self.0.restore().unwrap_or(b'E');
        let _ = std::io::stdout().write_all(&[result]);
    }
}

pub(super) fn pause() -> Option<Pause> {
    // The test harness calls the wireless backends directly with isolated
    // buses. Only the separate Flatpak guard command may change the desktop.
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new(super::COMMAND)) {
        return None;
    }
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
        b'D' => "location_already_disabled",
        b'E' => "location_restore_pending",
        b'F' => "location_pause_failed",
        _ => "location_unavailable",
    }
}

pub(super) fn report(child: &mut Child) {
    let mut code = [0];
    if let Some(mut pipe) = child.stdout.take()
        && pipe.read_exact(&mut code).is_ok()
    {
        log(label(code[0]));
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
                    log(label(lease.restore().unwrap_or(b'E')));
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
    fn exact_user_override_or_inherited_default_survives_helper_loss() {
        for original in [Value::Default, Value::Enabled, Value::Disabled] {
            let path = super::super::tests::scratch("location");
            let pref = mock(original);
            let mut first = Lease::open(&path, &pref).unwrap();
            assert_ne!(first.begin().unwrap(), original == Value::Disabled);
            assert_eq!(pref.value.get(), Value::Disabled);
            assert!(Lease::open(&path, &pref).is_err());
            drop(first);
            let mut retry = Lease::open(&path, &pref).unwrap();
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
        assert!(lease.restore().is_err());
        pref.fail.set(false);
        assert_eq!(lease.restore().unwrap(), b'P');
        assert_eq!(pref.value.get(), Value::Enabled);
        assert!(lease.begin().unwrap());
        pref.value.set(Value::Default);
        assert_eq!(lease.restore().unwrap(), b'P');
        assert_eq!(pref.value.get(), Value::Default);
        std::fs::write(&path, b"wrong").unwrap();
        assert!(lease.begin().is_err());
        assert_eq!(pref.writes.get(), 3);
        std::fs::remove_file(path).unwrap();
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
