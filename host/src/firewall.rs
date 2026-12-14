//! Installer-owned UDP exception. Never changes global firewall policy.
use anyhow::{ensure, Context, Result};
use std::{marker::PhantomData, path::Path, rc::Rc};
use windows::{
    core::{BSTR, HRESULT},
    Win32::{Foundation::VARIANT_TRUE, NetworkManagement::WindowsFirewall::*, System::Com::*},
};
const NAME: &str = "EvoParseq Host - installed UDP";
const GROUP: &str = "EvoParseq Host installer";
const PROFILES: i32 =
    NET_FW_PROFILE2_DOMAIN.0 | NET_FW_PROFILE2_PRIVATE.0 | NET_FW_PROFILE2_PUBLIC.0;
struct Apartment(PhantomData<Rc<()>>);
impl Apartment {
    fn open() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
        Ok(Self(PhantomData))
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}
pub(crate) trait Store {
    fn find(&self) -> Result<Option<INetFwRule>>;
    fn add(&self, rule: &INetFwRule) -> Result<()>;
    fn remove(&self) -> Result<()>;
}
// Drop the COM interface before uninitializing its creating apartment.
pub(crate) struct WindowsRules {
    rules: INetFwRules,
    _apartment: Apartment,
}
impl WindowsRules {
    fn open() -> Result<Self> {
        let apartment = Apartment::open()?;
        let policy: INetFwPolicy2 =
            unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)? };
        let rules = unsafe { policy.Rules()? };
        Ok(Self {
            rules,
            _apartment: apartment,
        })
    }
}
impl Store for WindowsRules {
    fn find(&self) -> Result<Option<INetFwRule>> {
        match unsafe { self.rules.Item(&BSTR::from(NAME)) } {
            Ok(rule) => Ok(Some(rule)),
            Err(error) if error.code() == HRESULT::from_win32(2) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
    fn add(&self, rule: &INetFwRule) -> Result<()> {
        unsafe { self.rules.Add(rule).map_err(Into::into) }
    }
    fn remove(&self) -> Result<()> {
        unsafe { self.rules.Remove(&BSTR::from(NAME)).map_err(Into::into) }
    }
}
fn draft(executable: &str) -> Result<INetFwRule> {
    unsafe {
        let rule: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
        rule.SetName(&BSTR::from(NAME))?;
        rule.SetGrouping(&BSTR::from(GROUP))?;
        rule.SetDescription(&BSTR::from(
            "Authenticated EvoParseq ICE/DTLS UDP; dynamic local ports, any peer source address.",
        ))?;
        rule.SetApplicationName(&BSTR::from(executable))?;
        // Set the protocol before its dependent port properties.
        rule.SetProtocol(NET_FW_IP_PROTOCOL_UDP.0)?;
        rule.SetLocalPorts(&BSTR::from("*"))?;
        rule.SetRemotePorts(&BSTR::from("*"))?;
        rule.SetLocalAddresses(&BSTR::from("*"))?;
        rule.SetRemoteAddresses(&BSTR::from("*"))?;
        rule.SetDirection(NET_FW_RULE_DIR_IN)?;
        rule.SetProfiles(PROFILES)?;
        rule.SetAction(NET_FW_ACTION_ALLOW)?;
        rule.SetEnabled(VARIANT_TRUE)?;
        Ok(rule)
    }
}
fn owned(rule: &INetFwRule, executable: &str) -> Result<bool> {
    unsafe {
        Ok(rule.Name()? == NAME
            && rule.Grouping()? == GROUP
            && rule
                .ApplicationName()?
                .to_string()
                .eq_ignore_ascii_case(executable)
            && rule.Protocol()? == NET_FW_IP_PROTOCOL_UDP.0
            && rule.Direction()? == NET_FW_RULE_DIR_IN)
    }
}
fn configured(rule: &INetFwRule) -> Result<bool> {
    unsafe {
        Ok(rule.Profiles()? == PROFILES
            && rule.Action()? == NET_FW_ACTION_ALLOW
            && rule.Enabled()?.as_bool()
            && rule.LocalPorts()? == "*"
            && rule.RemotePorts()? == "*"
            && rule.LocalAddresses()? == "*"
            && rule.RemoteAddresses()? == "*")
    }
}
fn remove_owned(store: &impl Store, executable: &str) -> Result<()> {
    if let Some(rule) = store.find()? {
        ensure!(
            owned(&rule, executable)?,
            "Installer firewall rule was replaced; refusing to remove another rule"
        );
        store.remove()?;
    }
    Ok(())
}
/// A failed installation rolls back only a rule created by that installation.
/// Existing installer rules and all manually configured rules are preserved.
pub(crate) struct Installation<S: Store = WindowsRules> {
    store: S,
    executable: String,
    created: bool,
}
impl Installation {
    pub(crate) fn new(executable: &Path) -> Result<Self> {
        Self::prepare(WindowsRules::open()?, executable.to_str().context("Invalid installed executable path")?)
            .context("Cannot install host UDP firewall exception; administrator access and local policy permission are required")
    }
}
impl<S: Store> Installation<S> {
    fn prepare(store: S, executable: &str) -> Result<Self> {
        let created = match store.find()? {
            Some(rule) => {
                ensure!(
                    owned(&rule, executable)? && configured(&rule)?,
                    "Installer firewall rule conflicts with an existing rule; no rule was changed"
                );
                false
            }
            None => {
                store.add(&draft(executable)?)?;
                true
            }
        };
        Ok(Self {
            store,
            executable: executable.to_owned(),
            created,
        })
    }
    pub(crate) fn commit(mut self) {
        self.created = false;
    }
}
impl<S: Store> Drop for Installation<S> {
    fn drop(&mut self) {
        if self.created && remove_owned(&self.store, &self.executable).is_err() {
            eprintln!("Cannot roll back installer-owned host firewall rule; remove it from Windows Firewall before retrying installation");
        }
    }
}
pub(crate) fn installed(executable: &Path) -> Result<bool> {
    let store = WindowsRules::open()?;
    match store.find()? {
        Some(rule) => {
            ensure!(
                owned(
                    &rule,
                    executable.to_str().context("Invalid executable path")?
                )? && configured(&rule)?,
                "Installer firewall rule conflicts with an existing rule"
            );
            Ok(true)
        }
        None => Ok(false),
    }
}
pub(crate) fn uninstall(executable: &Path) -> Result<()> {
    remove_owned(
        &WindowsRules::open()?,
        executable
            .to_str()
            .context("Invalid installed executable path")?,
    )
    .context("Cannot remove installer-owned host UDP firewall exception")
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    #[derive(Default)]
    struct Fake {
        rule: RefCell<Option<INetFwRule>>,
        fail_find: Cell<bool>,
        fail_add: Cell<bool>,
        removed: Cell<usize>,
    }
    impl Store for &Fake {
        fn find(&self) -> Result<Option<INetFwRule>> {
            ensure!(!self.fail_find.get(), "lookup denied");
            Ok(self.rule.borrow().clone())
        }
        fn add(&self, rule: &INetFwRule) -> Result<()> {
            ensure!(!self.fail_add.get(), "add denied");
            *self.rule.borrow_mut() = Some(rule.clone());
            Ok(())
        }
        fn remove(&self) -> Result<()> {
            self.rule.borrow_mut().take();
            self.removed.set(self.removed.get() + 1);
            Ok(())
        }
    }
    const EXE: &str = r"C:\Program Files\EvoParseqHost\evoparseq-host.exe";
    #[test]
    fn install_commit_uninstall_and_failed_install_rollback_are_scoped() {
        let _apartment = Apartment::open().unwrap();
        let store = Fake::default();
        drop(Installation::prepare(&store, EXE).unwrap());
        assert_eq!(store.removed.get(), 1);
        assert!(store.rule.borrow().is_none());
        Installation::prepare(&store, EXE).unwrap().commit();
        let rule = (&store).find().unwrap().unwrap();
        assert!(owned(&rule, EXE).unwrap());
        assert!(configured(&rule).unwrap());
        assert!(!owned(&rule, r"C:\other.exe").unwrap());
        drop(Installation::prepare(&store, EXE).unwrap());
        assert_eq!(
            store.removed.get(),
            1,
            "pre-existing rule must survive rollback"
        );
        remove_owned(&&store, EXE).unwrap();
        remove_owned(&&store, EXE).unwrap();
        assert_eq!(store.removed.get(), 2);
    }
    #[test]
    fn conflicts_and_policy_errors_do_not_modify_the_firewall() {
        let _apartment = Apartment::open().unwrap();
        let store = Fake::default();
        store.fail_find.set(true);
        assert!(Installation::prepare(&store, EXE).is_err());
        store.fail_find.set(false);
        store.fail_add.set(true);
        assert!(Installation::prepare(&store, EXE).is_err());
        store.fail_add.set(false);
        let rule = draft(EXE).unwrap();
        unsafe {
            rule.SetRemoteAddresses(&BSTR::from("127.0.0.1")).unwrap();
        }
        let original_addresses = unsafe { rule.RemoteAddresses().unwrap() };
        *store.rule.borrow_mut() = Some(rule.clone());
        assert!(Installation::prepare(&store, EXE).is_err());
        unsafe {
            rule.SetApplicationName(&BSTR::from(r"C:\other.exe"))
                .unwrap();
        }
        assert!(Installation::prepare(&store, EXE).is_err());
        assert!(remove_owned(&&store, EXE).is_err());
        assert_eq!(store.removed.get(), 0);
        assert_eq!(
            unsafe { rule.RemoteAddresses().unwrap().to_string() },
            original_addresses.to_string()
        );
    }
}
