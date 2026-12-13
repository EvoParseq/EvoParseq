//! Offline primitive cost probe. Not an authenticated protocol or live security.
use aes_gcm::{
    aead::{AeadInPlace, KeyInit},
    Aes256Gcm, Nonce,
};
use ml_kem::{
    kem::{Decapsulate, Encapsulate, Kem},
    KeyExport, MlKem768,
};
use std::time::Instant;

fn summary(label: &str, values: &mut [f64]) -> String {
    assert!(!values.is_empty());
    values.sort_by(f64::total_cmp);
    format!(
        "{label} median_us={:.3} p95_us={:.3} max_us={:.3}",
        values[values.len() / 2],
        values[(values.len() * 95 / 100).min(values.len() - 1)],
        values[values.len() - 1]
    )
}
fn run(rounds: usize) -> Vec<String> {
    assert!((1..=100_000).contains(&rounds));
    let mut generate = Vec::with_capacity(rounds);
    let mut encapsulate = Vec::with_capacity(rounds);
    let mut decapsulate = Vec::with_capacity(rounds);
    let mut seal = Vec::with_capacity(rounds);
    let mut open = Vec::with_capacity(rounds);
    // Explicitly synthetic benchmark key. Never a production key schedule.
    let cipher = Aes256Gcm::new_from_slice(&[42; 32]).unwrap();
    let mut sizes = (0, 0);
    for counter in 0..rounds {
        let start = Instant::now();
        let (dk, ek) = MlKem768::generate_keypair();
        generate.push(start.elapsed().as_secs_f64() * 1e6);
        let start = Instant::now();
        let (ct, sender) = ek.encapsulate();
        encapsulate.push(start.elapsed().as_secs_f64() * 1e6);
        let start = Instant::now();
        let receiver = dk.decapsulate(&ct);
        decapsulate.push(start.elapsed().as_secs_f64() * 1e6);
        assert_eq!(sender, receiver);
        sizes = (ek.to_bytes().len(), ct.len());
        let mut bytes = [0x5a; 1100];
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&(counter as u64).to_be_bytes());
        let start = Instant::now();
        let tag = cipher
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), b"offline probe", &mut bytes)
            .unwrap();
        seal.push(start.elapsed().as_secs_f64() * 1e6);
        let start = Instant::now();
        cipher
            .decrypt_in_place_detached(
                Nonce::from_slice(&nonce),
                b"offline probe",
                &mut bytes,
                &tag,
            )
            .unwrap();
        open.push(start.elapsed().as_secs_f64() * 1e6);
        assert_eq!(bytes, [0x5a; 1100]);
    }
    vec![format!("offline_only=true authenticated_protocol=false rounds={rounds} mlkem768_public_bytes={} ciphertext_bytes={} aead_tag_bytes=16",sizes.0,sizes.1),
        summary("mlkem768_generate",&mut generate),summary("mlkem768_encapsulate",&mut encapsulate),
        summary("mlkem768_decapsulate",&mut decapsulate),summary("aes256gcm_seal_1100",&mut seal),
        summary("aes256gcm_open_1100",&mut open)]
}
fn main() {
    for line in run(256) {
        println!("{line}")
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn primitive_probe_roundtrips_and_reports_only_costs() {
        let report = run(4);
        assert_eq!(report.len(), 6);
        assert!(report[0].contains("public_bytes=1184 ciphertext_bytes=1088"));
        assert!(report
            .iter()
            .skip(1)
            .all(|s| s.contains("median_us=") && s.contains("p95_us=")));
        let mut values = [3., 1., 2.];
        assert_eq!(
            summary("sample", &mut values),
            "sample median_us=2.000 p95_us=3.000 max_us=3.000"
        );
    }
    #[test]
    fn authenticated_bytes_reject_modified_tag() {
        let cipher = Aes256Gcm::new_from_slice(&[42; 32]).unwrap();
        let nonce = Nonce::from_slice(&[0; 12]);
        let mut bytes = [7; 1100];
        let mut tag = cipher
            .encrypt_in_place_detached(nonce, b"fixture", &mut bytes)
            .unwrap();
        tag[0] ^= 1;
        assert!(cipher
            .decrypt_in_place_detached(nonce, b"fixture", &mut bytes, &tag)
            .is_err());
    }
}
