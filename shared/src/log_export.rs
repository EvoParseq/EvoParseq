//! Manual snapshots only. Never change the live logger, its ACL or its rotation.
use anyhow::{ensure, Context, Result};
use std::{
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::Path,
};

pub const LABEL: &str = "Download logs";
pub const MAX_PAIR: usize = 2 * crate::event_log::MAX_BYTES as usize;

pub fn snapshot(current: &Path) -> Result<Vec<u8>> {
    snapshot_using(current, |path| File::open(path))
}

pub fn snapshot_using(
    current: &Path,
    open: impl Fn(&Path) -> std::io::Result<File>,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for path in [current.with_extension("previous.jsonl"), current.to_owned()] {
        match open(&path) {
            Ok(file) => append(file, &mut bytes)?,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(bytes)
}

fn append(file: File, output: &mut Vec<u8>) -> Result<()> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= crate::event_log::MAX_BYTES,
        "Invalid diagnostic log"
    );
    let start = output.len();
    file.take(meta.len()).read_to_end(output)?;
    // Rotation or a concurrent write can leave an incomplete last record.
    let complete = output[start..]
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |i| i + 1);
    output.truncate(start + complete);
    Ok(())
}

pub fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_PAIR,
        "No diagnostic records available"
    );
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .write(true)
        .create_new(true)
        .open(path)
        .context("Choose a new file in a writable folder")?;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

#[cfg(windows)]
pub fn known_folder(id: &windows_sys::core::GUID) -> Result<std::path::PathBuf> {
    use std::{os::windows::ffi::OsStringExt, path::PathBuf, ptr::null_mut};
    use windows_sys::Win32::{System::Com::CoTaskMemFree, UI::Shell::*};
    unsafe {
        let mut p = null_mut();
        let hr = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT as _, null_mut(), &mut p);
        ensure!(hr >= 0, "Windows known folder: 0x{:08X}", hr as u32);
        struct Free(*mut u16);
        impl Drop for Free {
            fn drop(&mut self) {
                unsafe {
                    CoTaskMemFree(self.0.cast());
                }
            }
        }
        let _owned = Free(p);
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
            ensure!(len <= 32767, "Known folder path too long");
        }
        Ok(PathBuf::from(std::ffi::OsString::from_wide(
            std::slice::from_raw_parts(p, len),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_complete_records_from_the_two_generations_are_saved() {
        let root = std::env::temp_dir().join(evoparseq_core::signaling::session_id().unwrap());
        std::fs::create_dir(&root).unwrap();
        let log = root.join("connection.jsonl");
        let out = root.join("export.jsonl");
        std::fs::write(root.join("settings.json"), "private").unwrap();
        assert!(snapshot(&log).unwrap().is_empty());
        assert!(save(&out, &[]).is_err());
        assert!(!out.exists());
        std::fs::write(&log, b"2\n3").unwrap();
        assert_eq!(snapshot(&log).unwrap(), b"2\n");
        std::fs::write(log.with_extension("previous.jsonl"), b"1\n").unwrap();
        let records = snapshot(&log).unwrap();
        assert_eq!(records, b"1\n2\n");
        save(&out, &records).unwrap();
        assert!(save(&out, b"4\n").is_err());
        assert_eq!(std::fs::read(&out).unwrap(), records);
        assert_eq!(std::fs::read(&log).unwrap(), b"2\n3");
        File::create(&log)
            .unwrap()
            .set_len(crate::event_log::MAX_BYTES + 1)
            .unwrap();
        assert!(snapshot(&log).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
