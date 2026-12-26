//! Address the running supplicant by its unique bus owner. No service activation,
//! saved profile edits, shell commands or NetworkManager control permissions.
use crate::network::ScanSupport;
use anyhow::{Result, ensure};
use std::collections::HashMap;
use zbus::{
    Connection,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

const PROPS: &str = "org.freedesktop.DBus.Properties";
const WPA: &str = "fi.w1.wpa_supplicant1";
const ROOT: &str = "/fi/w1/wpa_supplicant1";
const IFACE: &str = "fi.w1.wpa_supplicant1.Interface";
const NETWORK: &str = "fi.w1.wpa_supplicant1.Network";

pub(super) struct Bus {
    pub conn: Connection,
    pub id: String,
    pub owner: String,
}

impl Bus {
    pub async fn connect() -> Result<Self> {
        Self::open(Connection::system().await?).await
    }

    pub async fn open(conn: Connection) -> Result<Self> {
        Self::service(conn, WPA).await
    }

    pub async fn service(conn: Connection, name: &str) -> Result<Self> {
        let bus = zbus::fdo::DBusProxy::new(&conn).await?;
        let owner = bus.get_name_owner(name.try_into()?).await?.to_string();
        let id = bus.get_id().await?.to_string();
        Ok(Self { conn, id, owner })
    }

    pub async fn get(&self, path: &str, api: &str, key: &str) -> Result<OwnedValue> {
        Ok(self
            .conn
            .call_method(
                Some(self.owner.as_str()),
                path,
                Some(PROPS),
                "Get",
                &(api, key),
            )
            .await?
            .body()
            .deserialize()?)
    }

    pub async fn interface(&self, name: &str) -> Result<OwnedObjectPath> {
        Ok(self
            .conn
            .call_method(
                Some(self.owner.as_str()),
                ROOT,
                Some(WPA),
                "GetInterface",
                &(name,),
            )
            .await?
            .body()
            .deserialize()?)
    }

    pub async fn current(&self, interface: &str) -> Result<OwnedObjectPath> {
        let state = String::try_from(self.get(interface, IFACE, "State").await?)?;
        ensure!(state == "completed", "Wi-Fi is not associated");
        let path = self.association(interface).await?;
        ensure!(path.as_str() != "/", "No current Wi-Fi network");
        Ok(path)
    }

    // During a rekey the state can leave "completed" while the same
    // CurrentNetwork is still selected. Only activation needs the state check.
    pub async fn association(&self, interface: &str) -> Result<OwnedObjectPath> {
        Ok(OwnedObjectPath::try_from(
            self.get(interface, IFACE, "CurrentNetwork").await?,
        )?)
    }

    pub async fn policy(&self, network: &str) -> Result<Option<String>> {
        let value = self.get(network, NETWORK, "Properties").await?;
        let mut fields = HashMap::<String, OwnedValue>::try_from(value)?;
        // Get() returns the supplicant's configuration syntax, including quotes.
        // Never keep or log the dictionary, which can contain identifying data.
        Ok(fields.remove("bgscan").map(String::try_from).transpose()?)
    }

    pub async fn write(&self, network: &str, policy: &str) -> Result<()> {
        // Set() accepts an unquoted string. Only mutate this one property.
        let change = Value::from(HashMap::from([("bgscan", Value::from(policy))]));
        self.conn
            .call_method(
                Some(self.owner.as_str()),
                network,
                Some(PROPS),
                "Set",
                &(NETWORK, "Properties", change),
            )
            .await?;
        Ok(())
    }

    pub async fn watch(&self, interface: &str) -> Result<zbus::proxy::SignalStream<'static>> {
        let proxy = zbus::Proxy::new_owned(
            self.conn.clone(),
            self.owner.clone(),
            interface.to_owned(),
            PROPS,
        )
        .await?;
        Ok(proxy.receive_signal("PropertiesChanged").await?)
    }

    pub async fn probe(&self) -> Result<ScanSupport> {
        let paths = Vec::<OwnedObjectPath>::try_from(self.get(ROOT, WPA, "Interfaces").await?)?;
        for interface in paths {
            if let Ok(path) = self.current(interface.as_str()).await
                && super::lease::original(self.policy(path.as_str()).await?.as_deref()).is_some()
            {
                return Ok(ScanSupport::Compatible);
            }
        }
        Ok(ScanSupport::Unavailable)
    }
}

pub(super) fn failure(error: &anyhow::Error) -> ScanSupport {
    if matches!(error.downcast_ref::<zbus::Error>(), Some(zbus::Error::MethodError(name, ..))
        if name.as_str() == "org.freedesktop.DBus.Error.AccessDenied")
        || matches!(
            error.downcast_ref::<zbus::fdo::Error>(),
            Some(zbus::fdo::Error::AccessDenied(_))
        )
    {
        ScanSupport::Denied
    } else {
        ScanSupport::Unavailable
    }
}
