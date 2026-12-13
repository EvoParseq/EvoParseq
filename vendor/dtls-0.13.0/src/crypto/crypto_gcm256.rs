//! RFC 5288/5289 AES-256-GCM records. Explicit nonce = epoch || sequence.
//! Fail closed before 2^32 sequence values under a write key; reconnect for fresh keys.
use crate::{
    content::ContentType,
    crypto::generate_aead_additional_data,
    error::{Error, Result},
    record_layer::record_layer_header::*,
};
use aes_gcm::{aead::AeadInPlace, Aes256Gcm, KeyInit, Nonce, Tag};
use std::io::Cursor;
#[derive(Clone)]
pub struct CryptoGcm256 {
    local: Aes256Gcm,
    remote: Aes256Gcm,
    local_iv: [u8; 4],
    remote_iv: [u8; 4],
}
impl CryptoGcm256 {
    pub fn new(
        local_key: &[u8],
        local_iv: &[u8],
        remote_key: &[u8],
        remote_iv: &[u8],
    ) -> Result<Self> {
        Ok(Self {
            local: Aes256Gcm::new_from_slice(local_key).map_err(|e| Error::Other(e.to_string()))?,
            remote: Aes256Gcm::new_from_slice(remote_key)
                .map_err(|e| Error::Other(e.to_string()))?,
            local_iv: local_iv
                .try_into()
                .map_err(|_| Error::Other("Invalid GCM IV length".into()))?,
            remote_iv: remote_iv
                .try_into()
                .map_err(|_| Error::Other("Invalid GCM IV length".into()))?,
        })
    }
    pub fn encrypt(&self, h: &RecordLayerHeader, raw: &[u8]) -> Result<Vec<u8>> {
        if raw.len() < RECORD_LAYER_HEADER_SIZE
            || h.sequence_number >= u32::MAX as u64
            || raw.len() - RECORD_LAYER_HEADER_SIZE > u16::MAX as usize - 24
        {
            return Err(Error::Other("Invalid AES-256-GCM record".into()));
        }
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&self.local_iv);
        nonce[4..6].copy_from_slice(&h.epoch.to_be_bytes());
        nonce[6..].copy_from_slice(&h.sequence_number.to_be_bytes()[2..]);
        let aad = generate_aead_additional_data(h, raw.len() - RECORD_LAYER_HEADER_SIZE);
        let mut out = Vec::with_capacity(raw.len() + 24);
        out.extend_from_slice(&raw[..RECORD_LAYER_HEADER_SIZE]);
        out.extend_from_slice(&nonce[4..]);
        out.extend_from_slice(&raw[RECORD_LAYER_HEADER_SIZE..]);
        let tag = self
            .local
            .encrypt_in_place_detached(
                Nonce::from_slice(&nonce),
                &aad,
                &mut out[RECORD_LAYER_HEADER_SIZE + 8..],
            )
            .map_err(|e| Error::Other(e.to_string()))?;
        out.extend_from_slice(&tag);
        let length = (out.len() - RECORD_LAYER_HEADER_SIZE) as u16;
        out[RECORD_LAYER_HEADER_SIZE - 2..RECORD_LAYER_HEADER_SIZE]
            .copy_from_slice(&length.to_be_bytes());
        Ok(out)
    }
    pub fn decrypt(&self, input: &[u8]) -> Result<Vec<u8>> {
        let h = RecordLayerHeader::unmarshal(&mut Cursor::new(input))?;
        if input.len() != RECORD_LAYER_HEADER_SIZE + h.content_len as usize {
            return Err(Error::Other("AES-256-GCM record length mismatch".into()));
        }
        if h.content_type == ContentType::ChangeCipherSpec {
            return Ok(input.to_vec());
        }
        if input.len() < RECORD_LAYER_HEADER_SIZE + 24 {
            return Err(Error::Other("Truncated AES-256-GCM record".into()));
        }
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&self.remote_iv);
        nonce[4..].copy_from_slice(&input[RECORD_LAYER_HEADER_SIZE..RECORD_LAYER_HEADER_SIZE + 8]);
        let end = input.len() - 16;
        let aad = generate_aead_additional_data(&h, end - RECORD_LAYER_HEADER_SIZE - 8);
        let mut out = Vec::with_capacity(end - 8);
        out.extend_from_slice(&input[..RECORD_LAYER_HEADER_SIZE]);
        out.extend_from_slice(&input[RECORD_LAYER_HEADER_SIZE + 8..end]);
        self.remote
            .decrypt_in_place_detached(
                Nonce::from_slice(&nonce),
                &aad,
                &mut out[RECORD_LAYER_HEADER_SIZE..],
                Tag::from_slice(&input[end..]),
            )
            .map_err(|e| Error::Other(e.to_string()))?;
        Ok(out)
    }
}
