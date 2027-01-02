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
fn directory() -> Result<PathBuf> {
    let root =
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Local app data unavailable")?);
    ensure!(root.is_absolute(), "Invalid local app data path");
    Ok(root.join("EvoParseq").join("NVIDIA"))
}
fn pin() -> Result<&'static str> {
    PIN.context("This build has no approved RTX Video package")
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
pub fn verified() -> Result<Verified> {
    verify(directory()?, pin()?)
}

fn install(root: &Path, bytes: &[u8], hash: &str) -> Result<()> {
    check(bytes, hash)?;
    fs::create_dir_all(root)?;
    regular(root)?;
    for (name, part) in NAMES
        .iter()
        .zip([&bytes[..PDF], &bytes[PDF..END], &bytes[END..]])
    {
        let temp = root.join(format!("{name}.{}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .open(&temp)?;
        let wrote = file.write_all(part);
        drop(file);
        if let Err(e) = wrote.and_then(|_| fs::rename(&temp, root.join(name))) {
            let _ = fs::remove_file(temp);
            return Err(e.into());
        }
    }
    verify(root.to_owned(), hash)?;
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
    let guard = verify(root.clone(), hash).unwrap();
    for name in NAMES {
        assert!(fs::write(root.join(name), b"bad").is_err());
    }
    drop(guard);
    fs::write(root.join(NAMES[2]), b"d").unwrap();
    assert!(verify(root.clone(), hash).is_err());
    install(&root, &bytes, hash).unwrap();
    fs::write(root.join(NAMES[0]), b"d").unwrap();
    assert!(verify(root.clone(), hash).is_err());
    fs::remove_dir_all(root).unwrap();
}
