//! Opt-in component. No loader calls during download or installation.
use anyhow::{ensure, Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const NAMES: [&str; 3] = [
    "NVIDIA_RTX_Video_SDK_License.pdf",
    "nvngx_vsr.dll",
    "evoparseq_ngx_bridge.dll",
];
const PDF: usize = 136535;
const END: usize = PDF + 19140144;
const MAX: usize = END + 8 * 1024 * 1024;
const PIN: Option<&str> = option_env!("EVOPARSEQ_RTX_SHA256");

pub struct Verified {
    pub root: PathBuf,
    _locks: Vec<File>,
}
#[cfg(test)]
pub fn fixture(root: PathBuf) -> Verified {
    Verified {
        root,
        _locks: vec![],
    }
}
fn directory() -> Result<PathBuf> {
    let root =
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Local app data unavailable")?);
    ensure!(root.is_absolute(), "Invalid local app data path");
    Ok(root.join("EvoParseq").join("NVIDIA"))
}
fn pin() -> Result<&'static str> {
    PIN.filter(|s| s.len() == 64 && s.bytes().all(|v| v.is_ascii_hexdigit()))
        .context("This build has no approved RTX Video package")
}
fn check(bytes: &[u8], hash: &str) -> Result<()> {
    ensure!(
        (END + 1..=MAX).contains(&bytes.len()) && evoparseq_core::component_matches(bytes, hash),
        "RTX Video component integrity check failed"
    );
    Ok(())
}
fn regular(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)?.file_attributes() & 0x400 == 0,
        "RTX component cannot use a reparse point"
    );
    Ok(())
}
fn verify(root: PathBuf, hash: &str) -> Result<Verified> {
    regular(&root)?;
    let mut locks = Vec::new();
    let mut bytes = Vec::new();
    for (i, name) in NAMES.iter().enumerate() {
        let path = root.join(name);
        let file = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .custom_flags(0x00200000)
            .open(&path)?;
        let md = file.metadata()?;
        ensure!(
            md.is_file() && md.file_attributes() & 0x400 == 0,
            "Invalid RTX component file"
        );
        (&file)
            .take((MAX + 1 - bytes.len()) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(
            match i {
                0 => bytes.len() == PDF,
                1 => bytes.len() == END,
                _ => bytes.len() <= MAX,
            },
            "Invalid RTX component layout"
        );
        locks.push(file);
    }
    check(&bytes, hash)?;
    Ok(Verified {
        root,
        _locks: locks,
    })
}
fn component(root: &Path, hash: &str) -> PathBuf {
    root.join(format!("rtx-{}", &hash[..24]))
}
pub fn verified() -> Result<Verified> {
    let root = directory()?;
    regular(&root)?;
    verify(component(&root, pin()?), pin()?)
}
fn install(root: &Path, bytes: &[u8], hash: &str) -> Result<()> {
    check(bytes, hash)?;
    fs::create_dir_all(root)?;
    regular(root)?;
    let nonce = evoparseq_core::signaling::session_id()?;
    let staging = root.join(format!(".stage-{nonce}"));
    fs::create_dir(&staging)?;
    let result = (|| -> Result<()> {
        for (name, part) in NAMES
            .iter()
            .zip([&bytes[..PDF], &bytes[PDF..END], &bytes[END..]])
        {
            OpenOptions::new()
                .create_new(true)
                .write(true)
                .share_mode(0)
                .open(staging.join(name))?
                .write_all(part)?;
        }
        verify(staging.clone(), hash)?;
        promote(root, &staging, hash, &nonce)
    })();
    cleanup(&staging);
    result
}
// Never recurse into an unexpected directory or follow a reparse point.
fn cleanup(dir: &Path) {
    if regular(dir).is_ok() {
        for name in NAMES {
            let _ = fs::remove_file(dir.join(name));
        }
        let _ = fs::remove_dir(dir);
    }
}
fn promote(root: &Path, staging: &Path, hash: &str, nonce: &str) -> Result<()> {
    let target = component(root, hash);
    let backup = root.join(format!(".invalid-{nonce}"));
    let replaced = target.try_exists()?;
    if replaced {
        if verify(target.clone(), hash).is_ok() {
            return Ok(());
        }
        regular(&target)?;
        fs::rename(&target, &backup)?;
    }
    let moved = fs::rename(staging, &target);
    // Windows may require closing the staged handles to rename the directory.
    // Re-open under the final name even when another installer won the race.
    if let Err(error) = verify(target.clone(), hash) {
        if moved.is_ok() {
            fs::rename(&target, staging)?;
        }
        if replaced && !target.try_exists()? {
            fs::rename(&backup, &target)?;
        }
        moved?;
        return Err(error);
    }
    if replaced {
        cleanup(&backup);
    }
    Ok(())
}
async fn acquire(hash: &str) -> Result<Vec<u8>> {
    let name = format!("EvoParseq-RTX-{hash}.evortx");
    let local = std::env::current_exe()?.with_file_name(&name);
    if local.is_file() {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        tokio::fs::File::open(local)
            .await?
            .take((MAX + 1) as u64)
            .read_to_end(&mut bytes)
            .await?;
        return Ok(bytes);
    }
    let url =
        format!("https://github.com/EvoParseq/EvoParseq/releases/download/rtx-video-1.1.0/{name}");
    let mut response = reqwest::Client::builder()
        .https_only(true)
        .timeout(std::time::Duration::from_secs(90))
        .build()?
        .get(url)
        .send()
        .await?
        .error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(chunk.len() <= MAX - bytes.len(), "Oversized RTX package");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
// Do not contact the package server or touch the filesystem when the
// effective setting is off (including Zero copy and EvoHEVC).
pub async fn prepare_saved(quality: u8) -> Result<()> {
    if quality == 0 {
        return Ok(());
    }
    ensure().await
}

pub async fn ensure() -> Result<()> {
    let hash = pin()?;
    if tokio::task::spawn_blocking(|| verified().is_ok()).await? {
        return Ok(());
    }
    let bytes = acquire(hash)
        .await
        .context("RTX Video package unavailable for this build")?;
    tokio::task::spawn_blocking(move || install(&directory()?, &bytes, hash))
        .await?
        .context("Could not verify or install RTX Video")
}
#[test]
fn pin_layout_and_locks_protect_both_dlls() {
    let root = std::env::temp_dir().join(format!(
        "rtx-fixture-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let bytes = vec![42; END + 1];
    let hash = "4d58e5f0febb70f77ddce4f65f2afc6bf9cac71547ca9040bea669d1c3332356";
    assert!(install(&root, &bytes[..END], hash).is_err());
    assert!(install(&root, &bytes, "bad").is_err());
    assert!(!root.exists());
    install(&root, &bytes, hash).unwrap();
    let dir = component(&root, hash);
    let guard = verify(dir.clone(), hash).unwrap();
    for name in NAMES {
        assert!(fs::write(dir.join(name), b"bad").is_err());
    }
    install(&root, &bytes, hash).unwrap();
    drop(guard);
    fs::write(dir.join(NAMES[2]), b"d").unwrap();
    let missing = root.join("missing");
    assert!(promote(&root, &missing, hash, "retry").is_err());
    assert_eq!(fs::read(dir.join(NAMES[2])).unwrap(), b"d");
    fs::create_dir(&missing).unwrap();
    assert!(promote(&root, &missing, hash, "tampered").is_err());
    assert_eq!(fs::read(dir.join(NAMES[2])).unwrap(), b"d");
    cleanup(&missing);
    assert!(verify(dir.clone(), hash).is_err());
    install(&root, &bytes, hash).unwrap();
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    fs::write(dir.join(NAMES[0]), b"d").unwrap();
    assert!(verify(dir.clone(), hash).is_err());
    fs::remove_dir_all(root).unwrap();
}

// Only CI supplies a real component. Do not select or write the user's profile.
#[cfg(test)]
#[tokio::test(flavor = "current_thread")]
async fn isolated_sidecar_install() {
    let Some(source) = std::env::var_os("EVOPARSEQ_RTX_FIXTURE") else {
        return;
    };
    let hash = pin().unwrap();
    let name = format!("EvoParseq-RTX-{hash}.evortx");
    let sidecar = std::env::current_exe().unwrap().with_file_name(&name);
    if std::env::var_os("EVOPARSEQ_RTX_CHILD").is_some() {
        let root = directory().unwrap();
        assert!(root.starts_with(PathBuf::from(&source)));
        assert!(sidecar.is_file());
        let stale = if hash.starts_with('0') { "1" } else { "0" }.repeat(64);
        let previous = component(&root, &stale);
        fs::create_dir_all(&previous).unwrap();
        prepare_saved(0).await.unwrap();
        assert!(verified().is_err());
        prepare_saved(1).await.unwrap();
        assert!(previous.is_dir());
        let guard = verified().unwrap();
        assert_eq!(guard.root, component(&root, hash));
        assert_eq!(guard._locks.len(), 3);
        prepare_saved(4).await.unwrap();
        return;
    }
    let profile = PathBuf::from(&source).join(evoparseq_core::signaling::session_id().unwrap());
    struct Fixture<'a> {
        profile: &'a Path,
        sidecar: Option<&'a Path>,
    }
    impl Drop for Fixture<'_> {
        fn drop(&mut self) {
            if let Some(path) = self.sidecar {
                let _ = fs::remove_file(path);
            }
            let _ = fs::remove_dir_all(self.profile);
        }
    }
    fs::create_dir(&profile).unwrap();
    let mut fixture = Fixture {
        profile: &profile,
        sidecar: None,
    };
    let mut dst = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&sidecar)
        .unwrap();
    fixture.sidecar = Some(&sidecar);
    std::io::copy(
        &mut File::open(PathBuf::from(source).join(name)).unwrap(),
        &mut dst,
    )
    .unwrap();
    drop(dst);
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "rtx_install::isolated_sidecar_install",
            "--nocapture",
        ])
        .env("LOCALAPPDATA", &profile)
        .env("EVOPARSEQ_RTX_CHILD", "1")
        .status()
        .unwrap();
    assert!(status.success());
    assert!(component(&profile.join("EvoParseq/NVIDIA"), hash)
        .join(NAMES[2])
        .is_file());
    drop(fixture);
    assert!(!sidecar.exists() && !profile.exists());
}
