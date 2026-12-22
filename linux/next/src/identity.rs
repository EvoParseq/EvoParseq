//! Purpose-bound, portal-protected application secrets.
use anyhow::{Result, ensure};
use evoparseq_core::secure::Identity;
use std::{
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};
use zeroize::Zeroizing;
const KEY: &[u8] = b"client/identity/v1\0";
const TOKEN: &[u8] = b"client/turn/v1\0";

fn protect(purpose: &[u8], bytes: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= 16384,
        "Invalid secret size"
    );
    let mut plain = Zeroizing::new(Vec::with_capacity(purpose.len() + bytes.len()));
    plain.extend_from_slice(purpose);
    plain.extend_from_slice(bytes);
    crate::secure_storage::protect(&plain, true)
}
fn open(purpose: &[u8], bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let mut plain = Zeroizing::new(crate::secure_storage::protect(bytes, false)?);
    ensure!(
        plain.starts_with(purpose) && plain.len() > purpose.len(),
        "Unexpected secret type"
    );
    let size = plain.len() - purpose.len();
    plain.copy_within(purpose.len().., 0);
    use zeroize::Zeroize;
    plain[size..].zeroize();
    plain.truncate(size);
    Ok(plain)
}
pub fn create(path: &Path) -> Result<()> {
    let protected = protect(KEY, &Identity::generate().encode_secret())?;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&protected)?;
    file.sync_all()?;
    Ok(())
}
pub fn load_secure(path: &Path) -> Result<Identity> {
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(65537)
        .read_to_end(&mut data)?;
    Identity::decode_secret(&open(KEY, &data)?)
}
pub fn public_pairing_key(path: &Path) -> Result<String> {
    Ok(load_secure(path)?.public.to_string())
}
pub fn protect_secret(bytes: &[u8]) -> Result<Vec<u8>> {
    protect(TOKEN, bytes)
}
pub fn token(data: &[u8]) -> Result<Zeroizing<String>> {
    Ok(Zeroizing::new(
        std::str::from_utf8(&open(TOKEN, data)?)?.to_owned(),
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protected_identity_survives_restart_and_rejects_replacement() {
        crate::secure_storage::fixture(|| {
            let path =
                std::env::temp_dir().join(format!("evoparseq-pairing-{}", std::process::id()));
            create(&path).unwrap();
            let key = public_pairing_key(&path).unwrap();
            assert!(create(&path).is_err());
            assert_eq!(key, public_pairing_key(&path).unwrap());
            assert!(token(&std::fs::read(&path).unwrap()).is_err());
            std::fs::remove_file(path).unwrap();
            let mut secret = protect_secret(b"fixture").unwrap();
            assert_eq!(&**token(&secret).unwrap(), "fixture");
            assert!(open(KEY, &secret).is_err());
            *secret.last_mut().unwrap() ^= 1;
            assert!(token(&secret).is_err());
        });
    }
}
