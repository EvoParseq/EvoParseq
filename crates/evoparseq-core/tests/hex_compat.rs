//! Nostr's exact-size public-key/signature representation contract.
#[test]
fn nostr_hex_vectors_preserve_length_validation_and_case_handling() {
    for bytes in [
        vec![],
        vec![0, 15, 16, 128, 255],
        (0u8..=255).collect(),
        vec![0x5a; 64],
    ] {
        let text = faster_hex::hex_string(&bytes);
        assert_eq!(text.len(), bytes.len() * 2);
        let mut encoded = vec![0u8; text.len()];
        faster_hex::hex_encode(&bytes, &mut encoded).unwrap();
        assert_eq!(encoded, text.as_bytes());
        for text in [text.clone(), text.to_uppercase()] {
            let mut decoded = vec![0u8; bytes.len()];
            faster_hex::hex_decode(text.as_bytes(), &mut decoded).unwrap();
            assert_eq!(decoded, bytes);
        }
    }
    assert_eq!(faster_hex::hex_string(&[0, 15, 16, 128, 255]), "000f1080ff");
    for text in ["0", "001", "0g", "zz", "é", "\0\0", "0000"] {
        assert!(faster_hex::hex_decode(text.as_bytes(), &mut [0u8; 1]).is_err());
    }
    assert!(faster_hex::hex_encode(&[1, 2], &mut [0u8; 3]).is_err());
}
