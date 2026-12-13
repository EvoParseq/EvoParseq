//! RFC 9180 authenticated P-384/HKDF-SHA384/AES-256-GCM signaling.
//! The Nostr key is a discovery address; an independent P-384 key is pinned.
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as BASE64, Engine};
use hpke::{
    aead::AesGcm256, kdf::HkdfSha384, kem::DhP384HkdfSha384 as Kem, Deserializable,
    Kem as KemTrait, OpModeR, OpModeS, Serializable,
};
use nostr::prelude::{Keys, PublicKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;
type Private = <Kem as KemTrait>::PrivateKey;
type Public = <Kem as KemTrait>::PublicKey;
const DOMAIN: &[u8] = b"EvoParseq/classical-signaling/P384-AES256GCM/v1";
pub const KEY_PREFIX: &str = "epq1:";
#[derive(Clone)]
pub struct Peer {
    pub nostr: PublicKey,
    pub(crate) public: Public,
    signing: Public,
}
impl Peer {
    pub fn parse(text: &str) -> Result<Self> {
        ensure!(text.len() <= 512, "Pairing key too long");
        let body = text
            .strip_prefix(KEY_PREFIX)
            .context("P-384 pairing key required; update both identities and pair again")?;
        let (nostr, public) = body.split_once(':').context("Invalid pairing key")?;
        ensure!(
            nostr.len() == 64 && public.len() == 389,
            "Invalid pairing key size"
        );
        let (public, signing) = public
            .split_once(':')
            .context("Missing P-384 signing pin")?;
        ensure!(
            public.len() == 194 && signing.len() == 194,
            "Invalid pairing key size"
        );
        let public = decode_hex(public)?;
        let signing = decode_hex(signing)?;
        Ok(Self {
            nostr: PublicKey::from_hex(nostr)?,
            signing: Public::from_bytes(&signing)
                .map_err(|_| anyhow::anyhow!("Invalid P-384 signing point"))?,
            public: Public::from_bytes(&public)
                .map_err(|_| anyhow::anyhow!("Invalid P-384 public point"))?,
        })
    }
    pub fn signing_public_bytes(&self) -> Vec<u8> {
        self.signing.to_bytes().to_vec()
    }
}
impl std::fmt::Display for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{KEY_PREFIX}{}:{}:{}",
            self.nostr.to_hex(),
            hex(&self.public.to_bytes()),
            hex(&self.signing.to_bytes())
        )
    }
}
pub fn nostr_address(text: &str) -> Result<PublicKey> {
    if text.starts_with(KEY_PREFIX) {
        Ok(Peer::parse(text)?.nostr)
    } else {
        Ok(PublicKey::parse(text)?)
    }
}
pub struct Identity {
    pub keys: Keys,
    private: Private,
    signing: Private,
    pub public: Peer,
}
impl Identity {
    pub fn generate() -> Self {
        let keys = Keys::generate();
        let (private, public) = Kem::gen_keypair_with_rng(&mut rand::rng());
        let (signing, signing_public) = Kem::gen_keypair_with_rng(&mut rand::rng());
        let peer = Peer {
            nostr: keys.public_key(),
            public,
            signing: signing_public,
        };
        Self {
            keys,
            private,
            signing,
            public: peer,
        }
    }
    pub fn encode_secret(&self) -> Zeroizing<Vec<u8>> {
        let mut out = Zeroizing::new(Vec::with_capacity(132));
        out.extend_from_slice(b"EPQ2");
        out.extend_from_slice(&self.keys.secret_key().to_secret_bytes());
        out.extend_from_slice(&self.private.to_bytes());
        out.extend_from_slice(&self.signing.to_bytes());
        out
    }
    pub fn decode_secret(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() == 132 && bytes.starts_with(b"EPQ2"),
            "Legacy identity: create a new P-384 identity and pair both endpoints again"
        );
        let keys = Keys::new(nostr::prelude::SecretKey::from_slice(&bytes[4..36])?);
        let private = Private::from_bytes(&bytes[36..84])
            .map_err(|_| anyhow::anyhow!("Invalid protected P-384 key"))?;
        let signing = Private::from_bytes(&bytes[84..])
            .map_err(|_| anyhow::anyhow!("Invalid protected signing key"))?;
        let public = Peer {
            nostr: keys.public_key(),
            public: Kem::sk_to_pk(&private),
            signing: Kem::sk_to_pk(&signing),
        };
        Ok(Self {
            keys,
            private,
            signing,
            public,
        })
    }
    pub fn signing_secret(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(self.signing.to_bytes().to_vec())
    }
    pub fn seal(&self, peer: &Peer, plaintext: &[u8]) -> Result<String> {
        ensure!(plaintext.len() <= 32 * 1024, "Signaling payload too large");
        let info = info(&self.public, peer);
        let (enc, mut context) = hpke::setup_sender_with_rng::<AesGcm256, HkdfSha384, Kem>(
            &OpModeS::Auth((self.private.clone(), self.public.public.clone())),
            &peer.public,
            &info,
            &mut rand::rng(),
        )
        .map_err(|_| anyhow::anyhow!("P-384 signaling setup failed"))?;
        let ciphertext = context
            .seal(plaintext, DOMAIN)
            .map_err(|_| anyhow::anyhow!("Signaling encryption failed"))?;
        Ok(serde_json::to_string(&Envelope {
            profile: 1,
            enc: BASE64.encode(enc.to_bytes()),
            ciphertext: BASE64.encode(ciphertext),
        })?)
    }
    pub fn open(&self, peer: &Peer, encrypted: &str) -> Result<Zeroizing<Vec<u8>>> {
        ensure!(encrypted.len() <= 64 * 1024, "Signaling envelope too large");
        let envelope: Envelope = serde_json::from_str(encrypted)?;
        ensure!(
            envelope.profile == 1,
            "Unsupported signaling security profile"
        );
        let encoded = BASE64.decode(&envelope.enc)?;
        let ciphertext = BASE64.decode(&envelope.ciphertext)?;
        ensure!(
            encoded.len() == 97 && ciphertext.len() <= 32 * 1024 + 16,
            "Invalid signaling envelope size"
        );
        let enc = <Kem as KemTrait>::EncappedKey::from_bytes(&encoded)
            .map_err(|_| anyhow::anyhow!("Invalid signaling encapsulation"))?;
        let info = info(peer, &self.public);
        let mut context = hpke::setup_receiver::<AesGcm256, HkdfSha384, Kem>(
            &OpModeR::Auth(peer.public.clone()),
            &self.private,
            &enc,
            &info,
        )
        .map_err(|_| anyhow::anyhow!("P-384 signaling setup failed"))?;
        Ok(Zeroizing::new(context.open(&ciphertext, DOMAIN).map_err(
            |_| anyhow::anyhow!("Signaling authentication failed"),
        )?))
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    profile: u8,
    enc: String,
    ciphertext: String,
}
fn info(sender: &Peer, receiver: &Peer) -> Vec<u8> {
    let mut out = Vec::with_capacity(DOMAIN.len() + 258);
    out.extend_from_slice(DOMAIN);
    out.extend_from_slice(sender.nostr.as_bytes());
    out.extend_from_slice(receiver.nostr.as_bytes());
    out.extend_from_slice(&sender.signing.to_bytes());
    out.extend_from_slice(&receiver.signing.to_bytes());
    out
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn decode_hex(s: &str) -> Result<Vec<u8>> {
    ensure!(
        s.len().is_multiple_of(2) && s.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid pairing key encoding"
    );
    (0..s.len())
        .step_by(2)
        .map(|i| Ok(u8::from_str_radix(&s[i..i + 2], 16)?))
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_envelopes_keys_and_bounds_fail_before_crypto() {
        let a = Identity::generate();
        let b = Identity::generate();
        assert_eq!(
            nostr_address(&a.public.to_string()).unwrap(),
            a.keys.public_key()
        );
        assert_eq!(
            nostr_address(&a.keys.public_key().to_hex()).unwrap(),
            a.keys.public_key()
        );
        assert!(Peer::parse(&"x".repeat(513)).is_err());
        assert!(Peer::parse("epq1:no_separator").is_err());
        assert!(decode_hex("é").is_err());
        assert!(decode_hex("0").is_err());
        assert!(a.seal(&b.public, &vec![0; 32769]).is_err());
        assert!(a.open(&b.public, &"x".repeat(65537)).is_err());
        assert!(a.open(&b.public, "{}").is_err());
        let fields = a.public.to_string();
        let fields: Vec<_> = fields.split(':').collect();
        assert!(Peer::parse(&format!(
            "epq1:{}:{}:{}",
            fields[1],
            fields[2],
            "00".repeat(97)
        ))
        .is_err());
        assert!(Peer::parse(&format!(
            "epq1:{}:{}:{}",
            "00".repeat(32),
            "zz".repeat(97),
            fields[3]
        ))
        .is_err());
        let sealed = b.seal(&a.public, b"payload").unwrap();
        let mut envelope: Envelope = serde_json::from_str(&sealed).unwrap();
        envelope.enc = "!".into();
        assert!(a
            .open(&b.public, &serde_json::to_string(&envelope).unwrap())
            .is_err());
        envelope.enc = BASE64.encode([0; 97]);
        assert!(a
            .open(&b.public, &serde_json::to_string(&envelope).unwrap())
            .is_err());
        envelope.enc = BASE64.encode([0; 96]);
        assert!(a
            .open(&b.public, &serde_json::to_string(&envelope).unwrap())
            .is_err());
        let mut secret = a.encode_secret();
        secret[36..].fill(0);
        assert!(Identity::decode_secret(&secret).is_err());
        let key = a.public.to_string();
        assert_eq!(Peer::parse(&key).unwrap().signing_public_bytes().len(), 97);
        let invalid = key.replace(&key[70..], "zz");
        assert!(Peer::parse(&invalid).is_err());
    }
    #[test]
    fn protected_identity_pairs_and_authenticated_messages_reject_substitution() {
        let a = Identity::generate();
        let b = Identity::generate();
        let c = Identity::generate();
        let recovered = Identity::decode_secret(&a.encode_secret()).unwrap();
        assert_eq!(a.public.to_string(), recovered.public.to_string());
        assert_eq!(
            Peer::parse(&a.public.to_string()).unwrap().to_string(),
            a.public.to_string()
        );
        assert!(Identity::decode_secret(&[1; 32]).is_err());
        let sealed = a.seal(&b.public, b"private candidates").unwrap();
        assert_eq!(
            b.open(&a.public, &sealed).unwrap().as_slice(),
            b"private candidates"
        );
        assert!(b.open(&c.public, &sealed).is_err());
        let mut substituted = a.public.clone();
        substituted.public = c.public.public.clone();
        assert!(b.open(&substituted, &sealed).is_err());
        let mut substituted = a.public.clone();
        substituted.signing = c.public.signing.clone();
        assert!(b.open(&substituted, &sealed).is_err());
        assert!(c.open(&a.public, &sealed).is_err());
        assert!(a.open(&b.public, &sealed).is_err());
        let mut envelope: Envelope = serde_json::from_str(&sealed).unwrap();
        envelope.profile = 2;
        assert!(b
            .open(&a.public, &serde_json::to_string(&envelope).unwrap())
            .is_err());
        envelope.profile = 1;
        envelope.ciphertext = BASE64.encode([0; 32]);
        assert!(b
            .open(&a.public, &serde_json::to_string(&envelope).unwrap())
            .is_err());
        assert!(Peer::parse("old-npub").is_err());
        assert!(Peer::parse(&format!("epq1:{}:{}", "0".repeat(64), "0".repeat(194))).is_err());
    }
}
