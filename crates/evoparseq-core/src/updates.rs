//! Native-product release policy and presentation, independent of OS and media.
use anyhow::{bail, ensure, Result};
use semver::Version;
use serde::Deserialize;
pub const REPOSITORY: &str = "https://github.com/EvoParseq/EvoParseq";
pub const MARKER: &str = "<!-- evoparseq-native-release:1 -->";
pub const MAX_METADATA: usize = 1024 * 1024;
pub const PAGE_SIZE: usize = 100;
pub const API_HOST: &str = "api.github.com";
pub fn releases_path(page: u8) -> String {
    format!("/repos/EvoParseq/EvoParseq/releases?per_page={PAGE_SIZE}&page={page}")
}

pub const MAX_PAGES: u8 = 3;
pub const TITLE: &str = "Version & updates";
pub const RELEASE_NOTES: &str = "Release notes";
pub const CHECK: &str = "Check for updates";
pub const DOWNLOAD: &str = "Download from GitHub";
pub const CHANGELOG: &str = "What's new";
pub const NEXT_NOTES: &str = "https://github.com/EvoParseq/EvoParseq/blob/dev/CHANGELOG_NEXT.md";
pub const STABLE_NOTES: &str = "https://github.com/EvoParseq/EvoParseq/blob/main/CHANGELOG_NEXT.md";
pub fn notes_url() -> &'static str {
    notes_for_version(version())
}
fn notes_for_version(installed: &str) -> &'static str {
    if Version::parse(installed).is_ok_and(|v| v.pre.is_empty()) {
        STABLE_NOTES
    } else {
        NEXT_NOTES
    }
}
pub const MANUAL: &str = "Downloads open in your browser. Updates are installed manually.";
pub fn version() -> &'static str {
    include_str!("../../../VERSION_NEXT").trim()
}
pub fn bundled_notes() -> &'static str {
    include_str!("../../../CHANGELOG_NEXT.md")
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Component {
    #[cfg(all(target_os = "linux", feature = "linux-client"))]
    Flatpak,
    Client,
    Host,
}
impl Component {
    pub fn asset(self, version: &Version) -> String {
        match self {
            #[cfg(all(target_os = "linux", feature = "linux-client"))]
            Self::Flatpak => format!("EvoParseq-Linux-v{version}-x86_64.flatpak"),
            Self::Client => format!("EvoParseq-Client-v{version}-win64.zip"),
            Self::Host => format!("EvoParseq-Host-v{version}-win64.msi"),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Available {
    pub version: String,
    pub notes: String,
    pub download_url: String,
    pub release_url: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Current,
    NotPublished,
    Available(Available),
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Checking,
    Current,
    NotPublished,
    Available,
    Failed,
}
#[derive(Clone, Debug, Default)]
pub struct State {
    pub phase: Phase,
    startup: bool,
    pub release: Option<Available>,
}
impl State {
    pub fn begin(&mut self, startup: bool) -> bool {
        if self.phase == Phase::Checking {
            return false;
        }
        self.startup = startup && self.phase == Phase::Idle;
        self.phase = Phase::Checking;
        self.release = None;
        true
    }
    pub fn finish(&mut self, result: Result<Outcome>) {
        self.release = None;
        self.phase = match result {
            Ok(Outcome::Available(release)) => {
                self.release = Some(release);
                Phase::Available
            }
            Ok(Outcome::Current) => Phase::Current,
            Ok(Outcome::NotPublished) => Phase::NotPublished,
            Err(_) => Phase::Failed,
        };
    }
    pub fn notice(&self) -> Option<String> {
        self.release
            .as_ref()
            .filter(|_| self.startup)
            .map(|release| {
                format!(
                    "EvoParseq {} is available. You have {}.",
                    release.version,
                    version()
                )
            })
    }
    pub fn dismiss(&mut self) {
        self.startup = false;
    }
    pub fn status(&self) -> &'static str {
        match self.phase {
            Phase::Idle => "Check GitHub for a newer native EvoParseq release.",
            Phase::Checking => "Checking GitHub…",
            Phase::Current => "Your package is up to date.",
            Phase::NotPublished => "No release is available on GitHub yet.",
            Phase::Available => "A newer version is available.",
            Phase::Failed => "Could not check for updates. Try again later.",
        }
    }
    pub fn summary(&self) -> String {
        match &self.release {
            Some(release) => format!("EvoParseq {} is available.", release.version),
            None => self.status().to_owned(),
        }
    }
    pub fn notes(&self) -> &str {
        match &self.release {
            Some(r) => &r.notes,
            None => bundled_notes(),
        }
    }
}
#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    body: Option<String>,
    html_url: String,
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    state: String,
    size: u64,
}
// The native preview channel progresses through named phases. SemVer alone
// sorts "alpha" before "pre-alpha" for the same numeric version.
fn phase(v: &Version) -> Option<u8> {
    if v.pre.is_empty() {
        return Some(5);
    }
    let (label, n) = v.pre.as_str().split_once('.')?;
    if n.parse::<u64>().ok()? == 0 || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match label {
        "next" => Some(0),
        "pre-alpha" => Some(1),
        "alpha" => Some(2),
        "beta" => Some(3),
        "rc" => Some(4),
        _ => None,
    }
}
fn order(v: &Version) -> (u64, u64, u64, Option<u8>, &semver::Prerelease) {
    (v.major, v.minor, v.patch, phase(v), &v.pre)
}
pub fn tag_version(tag: &str, prerelease: bool) -> Option<Version> {
    let next = tag.starts_with("next-v");
    let v = Version::parse(tag.strip_prefix(if next { "next-v" } else { "v" })?).ok()?;
    let stage = phase(&v)?;
    if !v.build.is_empty() || next != (stage == 0) || prerelease == v.pre.is_empty() {
        return None;
    }
    Some(v)
}
fn link_version(tag: &str) -> Option<Version> {
    tag_version(tag, tag.contains('-'))
}
pub fn allowed_url(url: &str) -> bool {
    if matches!(url, NEXT_NOTES | STABLE_NOTES) {
        return true;
    }
    if let Some(tag) = url.strip_prefix(&format!("{REPOSITORY}/releases/tag/")) {
        return link_version(tag).is_some();
    }
    let Some(tail) = url.strip_prefix(&format!("{REPOSITORY}/releases/download/")) else {
        return false;
    };
    let Some((tag, name)) = tail.split_once('/') else {
        return false;
    };
    let Some(v) = link_version(tag) else {
        return false;
    };
    [
        Component::Client,
        Component::Host,
        #[cfg(all(target_os = "linux", feature = "linux-client"))]
        Component::Flatpak,
    ]
    .into_iter()
    .any(|c| name == c.asset(&v))
}
/// Bounded public-catalog check. A truncated catalog cannot establish absence.
pub fn check_with(
    component: Component,
    installed: &str,
    mut fetch: impl FnMut(u8) -> Result<Vec<u8>>,
) -> Result<Outcome> {
    let installed = Version::parse(installed)?;
    let mut best: Option<(Version, Available)> = None;
    let mut matched = false;
    let mut exhausted = false;
    for page in 1..=MAX_PAGES {
        let bytes = fetch(page)?;
        ensure!(bytes.len() <= MAX_METADATA, "Release metadata too large");
        let releases: Vec<Release> = serde_json::from_slice(&bytes)?;
        ensure!(releases.len() <= PAGE_SIZE, "Invalid release page size");
        exhausted = releases.len() < PAGE_SIZE;
        for release in releases {
            if release.draft || release.body.as_ref().and_then(|b| b.lines().next()) != Some(MARKER)
            {
                continue;
            }
            let Some(v) = tag_version(&release.tag_name, release.prerelease) else {
                continue;
            };
            if installed.pre.is_empty() && !v.pre.is_empty() {
                continue;
            }
            ensure!(release.assets.len() <= 64, "Too many release assets");
            let name = component.asset(&v);
            let assets: Vec<_> = release.assets.iter().filter(|a| a.name == name).collect();
            if assets.is_empty() {
                continue;
            }
            ensure!(assets.len() == 1, "Duplicate native assets");
            let asset = assets[0];
            let page_url = format!("{REPOSITORY}/releases/tag/{}", release.tag_name);
            let download_url =
                format!("{REPOSITORY}/releases/download/{}/{name}", release.tag_name);
            ensure!(
                asset.state == "uploaded"
                    && asset.size > 0
                    && asset.browser_download_url == download_url
                    && release.html_url == page_url,
                "Invalid native asset"
            );
            matched = true;
            if order(&v) <= order(&installed)
                || best
                    .as_ref()
                    .is_some_and(|(old, _)| order(old) >= order(&v))
            {
                continue;
            }
            let body = release.body.unwrap_or_default();
            ensure!(body.len() <= 32 * 1024, "Release notes too large");
            let notes = body
                .lines()
                .skip(1)
                .take_while(|line| !line.starts_with("<!-- evoparseq-security-scan:start -->"))
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_owned();
            best = Some((
                v.clone(),
                Available {
                    version: v.to_string(),
                    notes,
                    download_url,
                    release_url: page_url,
                },
            ));
        }
        if exhausted {
            break;
        }
    }
    if let Some((_, release)) = best {
        return Ok(Outcome::Available(release));
    }
    if !exhausted {
        bail!("Release catalog limit reached");
    }
    Ok(if matched {
        Outcome::Current
    } else {
        Outcome::NotPublished
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changelog_targets_follow_release_channels() {
        for (installed, branch) in [
            ("1.0.0-pre-alpha.4", "dev"),
            ("1.0.0-rc.1", "dev"),
            ("1.0.0", "main"),
        ] {
            let url = notes_for_version(installed);
            assert_eq!(url, format!("{REPOSITORY}/blob/{branch}/CHANGELOG_NEXT.md"));
            assert!(allowed_url(url));
        }
        assert!(!allowed_url(&format!(
            "{REPOSITORY}/blob/other/CHANGELOG_NEXT.md"
        )));
    }

    #[test]
    fn catalog_request_matches_the_shared_pagination_limit() {
        assert_eq!(API_HOST, "api.github.com");
        for page in 1..=MAX_PAGES {
            assert_eq!(
                releases_path(page),
                format!("/repos/EvoParseq/EvoParseq/releases?per_page=100&page={page}")
            );
        }
    }
    const INSTALLED: &str = "1.0.0-next.1";
    fn release(tag: &str) -> serde_json::Value {
        let pre = tag.contains('-');
        let v = tag_version(tag, pre).unwrap();
        let assets=[Component::Client,Component::Host].into_iter().map(|c|serde_json::json!({"name":c.asset(&v),"browser_download_url":format!("{REPOSITORY}/releases/download/{tag}/{}",c.asset(&v)),"state":"uploaded","size":100})).collect::<Vec<_>>();
        serde_json::json!({"tag_name":tag,"draft":false,"prerelease":pre,"body":format!("{MARKER}\nNew native features"),"html_url":format!("{REPOSITORY}/releases/tag/{tag}"),"assets":assets})
    }
    fn run(
        releases: Vec<serde_json::Value>,
        installed: &str,
        component: Component,
    ) -> Result<Outcome> {
        check_with(component, installed, |_| {
            Ok(serde_json::to_vec(&releases).unwrap())
        })
    }
    #[test]
    fn public_preview_updates_both_packages_in_release_order() {
        for component in [Component::Client, Component::Host] {
            let mut first = release("v1.0.0-pre-alpha.1");
            first["body"] = format!(
                "{MARKER}\r\nPreview notes\r\n<!-- evoparseq-security-scan:start -->report"
            )
            .into();
            let Outcome::Available(found) =
                run(vec![first.clone()], "1.0.0-next.38", component).unwrap()
            else {
                panic!("missing preview")
            };
            assert_eq!(found.notes, "Preview notes");
            assert!(allowed_url(&found.download_url) && allowed_url(&found.release_url));
            assert_eq!(
                run(vec![first.clone()], "1.0.0-pre-alpha.1", component).unwrap(),
                Outcome::Current
            );
            assert_eq!(
                run(vec![first], "1.0.0", component).unwrap(),
                Outcome::NotPublished
            );
            for (installed, next) in [
                ("1.0.0-pre-alpha.1", "1.0.0-pre-alpha.2"),
                ("1.0.0-pre-alpha.2", "1.0.0-pre-alpha.10"),
                ("1.0.0-pre-alpha.10", "1.0.0-alpha.1"),
                ("1.0.0-alpha.3", "1.0.0-beta.1"),
                ("1.0.0-beta.9", "1.0.0-rc.1"),
                ("1.0.0-rc.1", "1.0.0"),
            ] {
                let Outcome::Available(a) = run(
                    vec![
                        release(&format!("v{next}")),
                        release(&format!("v{installed}")),
                    ],
                    installed,
                    component,
                )
                .unwrap() else {
                    panic!("missing update")
                };
                assert_eq!(a.version, next);
                assert!(allowed_url(&a.download_url));
            }
        }
        for tag in [
            "v1.0.0-next.1",
            "v1.0.0-pre-alpha.0",
            "v1.0.0-pre-alpha",
            "v1.0.0-dev.5",
            "next-v1.0.0-alpha.1",
        ] {
            assert!(tag_version(tag, true).is_none());
        }
        assert!(tag_version("v1.0.0-pre-alpha.1", false).is_none());
    }
    #[test]
    fn native_channels_are_isolated_and_stable_migration_is_ordered() {
        assert!(Version::parse(version()).is_ok());
        assert!(allowed_url(notes_url()));
        assert_eq!(
            run(
                vec![release("next-v2.0.0-next.1")],
                "1.0.0",
                Component::Host
            )
            .unwrap(),
            Outcome::NotPublished
        );
        assert!(bundled_notes().contains(version()));
        let mut old = release("v99.0.0");
        old["body"] = "Legacy release".into();
        assert_eq!(
            run(vec![old], INSTALLED, Component::Client).unwrap(),
            Outcome::NotPublished
        );
        assert!(
            matches!(run(vec![release("next-v1.0.0-next.10"),release("next-v1.0.0-next.2")],INSTALLED,Component::Client).unwrap(),Outcome::Available(a) if a.version=="1.0.0-next.10")
        );
        for component in [Component::Client, Component::Host] {
            assert!(
                matches!(run(vec![release("v1.0.0")],INSTALLED,component).unwrap(),Outcome::Available(a) if a.version=="1.0.0" && a.notes=="New native features")
            );
            assert_eq!(
                run(vec![release("v1.0.0")], "1.0.0", component).unwrap(),
                Outcome::Current
            );
            assert_eq!(
                run(vec![release("v1.0.0")], "2.0.0-next.1", component).unwrap(),
                Outcome::Current
            );
        }
    }
    #[test]
    fn unsafe_links_drafts_and_wrong_assets_are_never_offered() {
        for (tag, pre) in [
            ("next-v1.0.0-next.0", true),
            ("next-v1.0.0-next.01", true),
            ("v1.0.0-next.1", false),
            ("next-v1.0.0-next.1", false),
            ("v1.0.0+build", false),
            ("v1.0.0/x", false),
        ] {
            assert!(tag_version(tag, pre).is_none());
        }
        let r = release("v1.0.0");
        for bad in [
            "https://evil.invalid/releases/tag/v1.0.0",
            "https://github.com/EvoParseq/EvoParseq/releases/download/v1.0.0/../evil.exe",
            "file:///tmp/x",
        ] {
            assert!(!allowed_url(bad));
        }
        for tag in ["v1.0.0", "next-v1.0.0-next.2"] {
            let v = link_version(tag).unwrap();
            for c in [Component::Client, Component::Host] {
                assert!(allowed_url(&format!(
                    "{REPOSITORY}/releases/download/{tag}/{}",
                    c.asset(&v)
                )));
            }
            assert!(allowed_url(&format!("{REPOSITORY}/releases/tag/{tag}")));
        }
        let mut draft = r.clone();
        draft["draft"] = true.into();
        assert_eq!(
            run(vec![draft], INSTALLED, Component::Client).unwrap(),
            Outcome::NotPublished
        );
        let mut no_asset = r.clone();
        no_asset["assets"] = serde_json::json!([]);
        assert_eq!(
            run(vec![no_asset], INSTALLED, Component::Client).unwrap(),
            Outcome::NotPublished
        );
        let mut bad = r.clone();
        bad["assets"][0]["browser_download_url"] = "https://evil.invalid/a.zip".into();
        assert!(run(vec![bad], INSTALLED, Component::Client).is_err());
        let mut dup = r.clone();
        let a = dup["assets"][0].clone();
        dup["assets"].as_array_mut().unwrap().push(a);
        assert!(run(vec![dup], INSTALLED, Component::Client).is_err());
        let mut note = r;
        note["body"] = format!("{MARKER}\n{}", "x".repeat(33000)).into();
        assert!(run(vec![note], INSTALLED, Component::Client).is_err());
    }
    #[test]
    fn pagination_requires_bounded_valid_assets_and_propagates_fetch_errors() {
        let mut calls = 0;
        let result = check_with(Component::Host, INSTALLED, |page| {
            calls += 1;
            Ok(serde_json::to_vec(&if page == 1 {
                vec![release("v0.1.0"); PAGE_SIZE]
            } else {
                vec![release("v1.0.0")]
            })
            .unwrap())
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert!(matches!(result,Outcome::Available(a) if a.version == "1.0.0"));
        assert!(check_with(Component::Host, "invalid", |_| panic!(
            "must validate first"
        ))
        .is_err());
        assert!(
            check_with(Component::Host, INSTALLED, |_| Err(anyhow::anyhow!(
                "isolated fetch failure"
            )))
            .is_err()
        );
        assert!(run(
            vec![release("v1.0.0"); PAGE_SIZE + 1],
            INSTALLED,
            Component::Host
        )
        .is_err());
        for (field, value) in [
            ("state", serde_json::json!("new")),
            ("size", serde_json::json!(0)),
            (
                "browser_download_url",
                serde_json::json!("https://untrusted.invalid"),
            ),
        ] {
            let mut r = release("v1.0.0");
            r["assets"][1][field] = value;
            assert!(run(vec![r], INSTALLED, Component::Host).is_err());
        }
        let mut r = release("v1.0.0");
        r["html_url"] = "https://untrusted.invalid".into();
        assert!(run(vec![r], INSTALLED, Component::Host).is_err());
        let mut r = release("v1.0.0");
        let a = r["assets"][0].clone();
        r["assets"] = serde_json::json!(vec![a; 65]);
        assert!(run(vec![r], INSTALLED, Component::Host).is_err());
        let mut r = release("v1.0.0");
        r["tag_name"] = "invalid".into();
        assert_eq!(
            run(vec![r], INSTALLED, Component::Host).unwrap(),
            Outcome::NotPublished
        );
    }
    #[test]
    fn network_and_catalog_limits_remain_unknown_and_ui_deduplicates() {
        assert!(check_with(Component::Client, INSTALLED, |_| Ok(vec![
            0;
            MAX_METADATA + 1
        ]))
        .is_err());
        assert!(check_with(Component::Client, INSTALLED, |_| Ok(b"bad".to_vec())).is_err());
        let many = vec![release("v0.1.0"); PAGE_SIZE];
        let mut calls = 0;
        assert!(check_with(Component::Client, INSTALLED, |_| {
            calls += 1;
            Ok(serde_json::to_vec(&many).unwrap())
        })
        .is_err());
        assert_eq!(calls, MAX_PAGES);
        let mut state = State::default();
        assert!(!state.status().is_empty());
        assert!(!state.summary().is_empty());
        assert_eq!(state.notes(), bundled_notes());
        assert!(state.begin(false));
        assert!(!state.begin(false));
        assert!(!state.status().is_empty());
        for result in [
            Ok(Outcome::Current),
            Ok(Outcome::NotPublished),
            Err(anyhow::anyhow!("isolated network error")),
        ] {
            state.finish(result);
            assert!(!state.status().is_empty());
            assert!(state.release.is_none());
            assert!(state.begin(false));
        }
        let Outcome::Available(a) =
            run(vec![release("v1.0.0")], INSTALLED, Component::Client).unwrap()
        else {
            panic!("fixture")
        };
        let mut startup = State::default();
        assert!(startup.begin(true));
        assert!(!startup.begin(true));
        assert!(startup.notice().is_none());
        startup.finish(Ok(Outcome::Available(a.clone())));
        assert!(startup.notice().unwrap().contains("1.0.0"));
        startup.dismiss();
        assert!(startup.notice().is_none());
        assert!(startup.release.is_some());
        state.finish(Ok(Outcome::Available(a)));
        assert!(state.notice().is_none());
        assert_eq!(state.phase, Phase::Available);
        assert_eq!(state.summary(), "EvoParseq 1.0.0 is available.");
        assert_eq!(state.notes(), "New native features");
        assert!(!state.status().is_empty());
    }
}
