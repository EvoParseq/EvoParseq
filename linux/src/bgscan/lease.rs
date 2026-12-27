//! Write-ahead undo for exactly one network on exactly one supplicant instance.
use super::bus::Bus;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

pub(super) fn original(value: Option<&str>) -> Option<&str> {
    let value = value?;
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    let mut fields = value.split(':');
    if value.len() > 80 || fields.next()? != "simple" {
        return None;
    }
    fields.next()?.parse::<u32>().ok()?;
    fields.next()?.parse::<i32>().ok()?;
    fields.next()?.parse::<u32>().ok()?;
    // Newer simple policies can specify a BTM query count. Keep the original
    // string intact, including this optional field, for a lossless restore.
    if let Some(queries) = fields.next() {
        queries.parse::<u32>().ok()?;
    }
    fields.next().is_none().then_some(value)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Undo {
    bus: String,
    owner: String,
    network: String,
    previous: String,
}

pub(super) struct Journal(File);

impl Journal {
    pub fn lock(path: &Path) -> Result<Self> {
        Self::lock_file(path).map(Self)
    }

    pub(super) fn lock_file(path: &Path) -> Result<File> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .mode(0o600)
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        ensure!(file.metadata()?.is_file(), "Invalid recovery file");
        file.try_lock()?;
        Ok(file)
    }

    pub fn pending(&self) -> Result<bool> {
        Ok(self.0.metadata()?.len() > 0)
    }

    fn load(&mut self) -> Result<Option<Undo>> {
        self.0.rewind()?;
        let mut bytes = vec![];
        Read::by_ref(&mut self.0)
            .take(2049)
            .read_to_end(&mut bytes)?;
        if bytes.is_empty() {
            return Ok(None);
        }
        ensure!(bytes.len() <= 2048, "Invalid recovery record");
        let undo: Undo = serde_json::from_slice(&bytes)?;
        ensure!(
            original(Some(&undo.previous)) == Some(undo.previous.as_str())
                && undo
                    .network
                    .starts_with("/fi/w1/wpa_supplicant1/Interfaces/")
                && undo.network.contains("/Networks/"),
            "Invalid recovery record"
        );
        Ok(Some(undo))
    }

    fn save(&mut self, undo: &Undo) -> Result<()> {
        self.0.rewind()?;
        self.0.set_len(0)?;
        self.0.write_all(&serde_json::to_vec(undo)?)?;
        self.0.sync_data()?;
        Ok(())
    }

    pub async fn pause(&mut self, bus: &Bus, interface: &str, network: &str) -> Result<()> {
        let current = bus.policy(network).await?;
        let previous =
            original(current.as_deref()).ok_or_else(|| anyhow::anyhow!("Unsupported policy"))?;
        // Never change a new association or a policy edited during setup.
        if bus.current(interface).await?.as_str() != network
            || bus.policy(network).await? != current
        {
            anyhow::bail!("Wi-Fi changed before activation");
        }
        self.save(&Undo {
            bus: bus.id.clone(),
            owner: bus.owner.clone(),
            network: network.to_owned(),
            previous: previous.to_owned(),
        })?;
        bus.write(network, "").await?;
        ensure!(
            paused(bus.policy(network).await?.as_deref()),
            "Pause unconfirmed"
        );
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        self.0.set_len(0)?;
        self.0.sync_data()?;
        Ok(())
    }

    pub async fn restore(&mut self, bus: &Bus) -> Result<()> {
        let Some(undo) = self.load()? else {
            return Ok(());
        };
        // A daemon restart can reuse the same object path. Address the original
        // unique owner only, and leave changes by NetworkManager untouched.
        if undo.bus == bus.id && undo.owner == bus.owner {
            let policy = match bus.policy(&undo.network).await {
                Err(e) if vanished(&e) => {
                    super::helper_log("supplicant_network_removed");
                    return self.clear();
                }
                result => result?,
            };
            if paused(policy.as_deref()) {
                bus.write(&undo.network, &undo.previous).await?;
                ensure!(
                    original(bus.policy(&undo.network).await?.as_deref())
                        == Some(undo.previous.as_str()),
                    "Restore unconfirmed"
                );
                super::helper_log("supplicant_restored");
            } else {
                super::helper_log("supplicant_change_preserved");
            }
        } else {
            super::helper_log("supplicant_owner_changed");
        }
        self.clear()
    }
}

fn paused(value: Option<&str>) -> bool {
    matches!(value, Some("\"\"" | ""))
}

fn vanished(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<zbus::Error>(), Some(zbus::Error::MethodError(name, ..))
        if matches!(name.as_str(), "org.freedesktop.DBus.Error.UnknownObject" |
              "org.freedesktop.DBus.Error.UnknownMethod"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accept_only_a_restorable_simple_policy() {
        assert_eq!(
            original(Some("\"simple:30:-65:300\"")),
            Some("simple:30:-65:300")
        );
        assert_eq!(
            original(Some("\"simple:30:-45:300:3\"")),
            Some("simple:30:-45:300:3")
        );
        for value in [
            None,
            Some(""),
            Some("\"\""),
            Some("learn:10:-70:80"),
            Some("simple:30:Bad:30"),
            Some("simple:10:-60:30:bad"),
            Some("simple:10:-60:30:5:6"),
            Some("simple:10:-60:300\""),
        ] {
            assert!(original(value).is_none());
        }
        assert!(!paused(None));
        assert!(paused(Some("")));
    }

    #[test]
    fn lock_is_exclusive_and_corrupt_records_never_become_writes() {
        let path = super::super::tests::scratch("journal");
        let mut journal = Journal::lock(&path).unwrap();
        assert!(Journal::lock(&path).is_err());
        assert!(journal.load().unwrap().is_none());
        journal.0.write_all(b"bad json").unwrap();
        assert!(journal.load().is_err());
        journal.clear().unwrap();
        journal.0.set_len(2050).unwrap();
        assert!(journal.load().is_err());
        drop(journal);
        std::fs::remove_file(path).unwrap();
    }
}
