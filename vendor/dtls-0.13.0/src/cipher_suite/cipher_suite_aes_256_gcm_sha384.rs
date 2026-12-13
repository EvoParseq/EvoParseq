//! Opt-in RFC 5289 suite; legacy default suite ordering is unchanged.
use super::*;
use crate::{crypto::crypto_gcm256::CryptoGcm256, prf::prf_encryption_keys};
#[derive(Clone, Default)]
pub struct CipherSuiteAes256GcmSha384 {
    gcm: Option<CryptoGcm256>,
}
impl CipherSuite for CipherSuiteAes256GcmSha384 {
    fn to_string(&self) -> String {
        "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384".into()
    }
    fn id(&self) -> CipherSuiteId {
        CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_256_Gcm_Sha384
    }
    fn certificate_type(&self) -> ClientCertificateType {
        ClientCertificateType::EcdsaSign
    }
    fn hash_func(&self) -> CipherSuiteHash {
        CipherSuiteHash::Sha384
    }
    fn is_psk(&self) -> bool {
        false
    }
    fn is_initialized(&self) -> bool {
        self.gcm.is_some()
    }
    fn init(&mut self, master: &[u8], client: &[u8], server: &[u8], is_client: bool) -> Result<()> {
        let k = prf_encryption_keys(master, client, server, 0, 32, 4, self.hash_func())?;
        self.gcm = Some(if is_client {
            CryptoGcm256::new(
                &k.client_write_key,
                &k.client_write_iv,
                &k.server_write_key,
                &k.server_write_iv,
            )?
        } else {
            CryptoGcm256::new(
                &k.server_write_key,
                &k.server_write_iv,
                &k.client_write_key,
                &k.client_write_iv,
            )?
        });
        Ok(())
    }
    fn encrypt(&self, h: &RecordLayerHeader, raw: &[u8]) -> Result<Vec<u8>> {
        self.gcm
            .as_ref()
            .ok_or_else(|| Error::Other("AES-256-GCM not initialized".into()))?
            .encrypt(h, raw)
    }
    fn decrypt(&self, raw: &[u8]) -> Result<Vec<u8>> {
        self.gcm
            .as_ref()
            .ok_or_else(|| Error::Other("AES-256-GCM not initialized".into()))?
            .decrypt(raw)
    }
}
