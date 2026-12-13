use crate::{
    cipher_suite::*,
    content::ContentType,
    crypto::{crypto_gcm256::CryptoGcm256, *},
    record_layer::record_layer_header::*,
};
use aes_gcm::{aead::AeadInPlace, Aes256Gcm, KeyInit, Nonce};
#[test]
fn aes256_known_answer_and_authenticated_records() {
    // NIST GCM all-zero AES-256 key, 96-bit zero IV, empty AAD, 16 zero bytes.
    let engine = Aes256Gcm::new_from_slice(&[0; 32]).unwrap();
    let mut plain = [0; 16];
    let tag = engine
        .encrypt_in_place_detached(Nonce::from_slice(&[0; 12]), b"", &mut plain)
        .unwrap();
    assert_eq!(
        plain,
        [
            0xce, 0xa7, 0x40, 0x3d, 0x4d, 0x60, 0x6b, 0x6e, 0x07, 0x4e, 0xc5, 0xd3, 0xba, 0xf3,
            0x9d, 0x18
        ]
    );
    assert_eq!(
        &tag[..],
        &[
            0xd0, 0xd1, 0xc8, 0xa7, 0x99, 0x99, 0x6b, 0xf0, 0x26, 0x5b, 0x98, 0xb5, 0xd4, 0x8a,
            0xb9, 0x19
        ]
    );
    let a = CryptoGcm256::new(&[1; 32], &[2; 4], &[3; 32], &[4; 4]).unwrap();
    let b = CryptoGcm256::new(&[3; 32], &[4; 4], &[1; 32], &[2; 4]).unwrap();
    for size in [0, 1, 1100, 16384] {
        let h = RecordLayerHeader {
            content_type: ContentType::ApplicationData,
            protocol_version: PROTOCOL_VERSION1_2,
            epoch: 1,
            sequence_number: size,
            content_len: size as u16,
        };
        let mut raw = Vec::new();
        h.marshal(&mut raw).unwrap();
        raw.extend(vec![7; size as usize]);
        let encrypted = a.encrypt(&h, &raw).unwrap();
        assert_eq!(encrypted.len(), raw.len() + 24);
        assert_eq!(
            &encrypted[13..21],
            &[0, 1, 0, 0, 0, 0, (size >> 8) as u8, size as u8]
        );
        assert_eq!(&b.decrypt(&encrypted).unwrap()[13..], &raw[13..]);
        assert!(a.decrypt(&encrypted).is_err());
        for pos in [0, 3, 5, 13, encrypted.len() - 1] {
            let mut bad = encrypted.clone();
            bad[pos] ^= 1;
            assert!(b.decrypt(&bad).is_err());
        }
        let mut bad = encrypted.clone();
        bad.push(0);
        assert!(b.decrypt(&bad).is_err());
        assert!(b.decrypt(&encrypted[..encrypted.len() - 1]).is_err());
        assert!(a
            .encrypt(
                &RecordLayerHeader {
                    sequence_number: 1 << 48,
                    ..h
                },
                &raw
            )
            .is_err());
    }
    assert!(a.decrypt(&[]).is_err());
    assert!(CryptoGcm256::new(&[1; 31], &[2; 4], &[3; 32], &[4; 4]).is_err());
    assert!(CryptoGcm256::new(&[1; 32], &[2; 3], &[3; 32], &[4; 4]).is_err());
}
#[test]
fn suite_negotiation_and_p384_signing() {
    let id = CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_256_Gcm_Sha384;
    assert_eq!(CipherSuiteId::from(0xc02cu16), id);
    assert_eq!(
        CipherSuiteId::from("TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384"),
        id
    );
    assert_eq!(format!("{id}"), "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384");
    let mut a = cipher_suite_for_id(id).unwrap();
    let mut b = cipher_suite_for_id(id).unwrap();
    assert!(!a.is_initialized());
    assert!(!a.is_psk());
    assert_eq!(a.hash_func().size(), 48);
    assert!(a.decrypt(&[]).is_err());
    assert!(a.encrypt(&RecordLayerHeader::default(), &[]).is_err());
    a.init(&[1; 48], &[2; 32], &[3; 32], true).unwrap();
    b.init(&[1; 48], &[2; 32], &[3; 32], false).unwrap();
    assert!(a.is_initialized());
    assert_eq!(a.id(), b.id());
    assert_eq!(a.to_string(), b.to_string());
    let h = RecordLayerHeader {
        content_type: ContentType::ApplicationData,
        protocol_version: PROTOCOL_VERSION1_2,
        epoch: 1,
        sequence_number: 42,
        content_len: 3,
    };
    let mut raw = Vec::new();
    h.marshal(&mut raw).unwrap();
    raw.extend(b"abc");
    assert_eq!(
        &b.decrypt(&a.encrypt(&h, &raw).unwrap()).unwrap()[13..],
        b"abc"
    );
    let cert = Certificate::from_p384_secret(&[1; 48], vec!["fixture.invalid".into()]).unwrap();
    assert_eq!(
        format!("{:?}", cert.private_key),
        "CryptoPrivateKey([REDACTED])"
    );
    let public = p384_certificate_public(cert.certificate[0].as_ref()).unwrap();
    assert_eq!(public.len(), 97);
    assert_eq!(cert.private_key.clone(), cert.private_key);
    assert!(p384_certificate_public(&[]).is_err());
    let p256 = Certificate::generate_self_signed(vec!["fixture.invalid".into()]).unwrap();
    assert!(p384_certificate_public(p256.certificate[0].as_ref()).is_err());
    let alg = crate::signature_hash_algorithm::SignatureHashAlgorithm {
        hash: crate::signature_hash_algorithm::HashAlgorithm::Sha384,
        signature: crate::signature_hash_algorithm::SignatureAlgorithm::Ecdsa,
    };
    let signature = generate_certificate_verify(b"transcript", &cert.private_key).unwrap();
    verify_certificate_verify(
        b"transcript",
        &alg,
        &signature,
        &[cert.certificate[0].to_vec()],
        false,
    )
    .unwrap();
    assert!(verify_certificate_verify(
        b"tampered",
        &alg,
        &signature,
        &[cert.certificate[0].to_vec()],
        false
    )
    .is_err());
}
#[test]
fn sha384_prf_matches_published_tls_vector() {
    fn bytes(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
    // IETF TLS vector, also retained by Botan src/tests/data/kdf/tls_prf.vec.
    let secret = bytes("b80b733d6ceefcdc71566ea48e5567df");
    let mut seed = b"test label".to_vec();
    seed.extend(bytes("cd665cf6a8447dd6ff8b27555edb7465"));
    let expected=bytes("7b0c18e9ced410ed1804f2cfa34a336a1c14dffb4900bb5fd7942107e81c83cde9ca0faa60be9fe34f82b1233c9146a0e534cb400fed2700884f9dc236f80edd8bfa961144c9e8d792eca722a7b32fc3d416d473ebc2c5fd4abfdad05d9184259b5bf8cd4d90fa0d31e2dec479e4f1a26066f2eea9a69236a3e52655c9e9aee691c8f3a26854308d5eaa3be85e0990703d73e56f");
    assert_eq!(
        crate::prf::prf_p_hash(&secret, &seed, 148, CipherSuiteHash::Sha384).unwrap(),
        expected
    );
    assert_eq!(CipherSuiteHash::Sha384.digest(b"abc").len(), 48);
}
