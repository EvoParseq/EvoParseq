//! Generate an addressed mail draft offline. Only the phone can send it.
use qrcode::{Color, QrCode};
pub const SHOW: &str = "Show QR code";
pub const HINT: &str =
    "Scan to draft an email. Replace qr-test@example.com with the recipient before sending.";

// Keep accepting previously shared text when pasted into the pairing form.
const LABEL: &str = "EvoParseq public key: ";

/// Remove only our exact label. The caller still validates the entire pairing key.
pub fn pairing_text(input: &str) -> &str {
    let text = input.trim();
    text.strip_prefix(LABEL).unwrap_or(text)
}

pub struct PairingQr {
    pub side: u32,
    /// Black runs (x, y, length) including the four-module quiet zone offset.
    pub runs: Vec<(u32, u32, u32)>,
}
impl PairingQr {
    pub fn new(public: &str) -> anyhow::Result<Self> {
        crate::secure::Peer::parse(public)?;
        // Peer::parse restricts the key to epq1, hexadecimal digits and colons.
        // Match the tested phone URI, including the reserved example recipient.
        let message = format!(
            "mailto:qr-test@example.com?subject=EvoParseq%20public%20key&body={}",
            public.replace(':', "%3A")
        );
        let code = QrCode::new(message.as_bytes())?;
        let width = code.width();
        let mut runs = Vec::new();
        for (y, row) in code.to_colors().chunks_exact(width).enumerate() {
            let mut x = 0;
            while x < width {
                if row[x] == Color::Light {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < width && row[x] == Color::Dark {
                    x += 1;
                }
                runs.push((start as u32 + 4, y as u32 + 4, (x - start) as u32));
            }
        }
        Ok(Self {
            side: width as u32 + 8,
            runs,
        })
    }
}
#[test]
fn public_key_modules_and_quiet_zone() {
    let key = crate::secure::Identity::generate().public.to_string();
    let qr = PairingQr::new(&key).unwrap();
    let message = format!("EvoParseq public key: {key}");
    assert!(message.len() <= 512);
    assert_eq!(pairing_text(&message), key);
    assert_eq!(pairing_text(&key), key);
    let body = key.split(':').collect::<Vec<_>>().join("%3A");
    let uri = format!("mailto:qr-test@example.com?subject=EvoParseq%20public%20key&body={body}");
    assert!(PairingQr::new(&format!("{key}&cc=other@example.com")).is_err());
    let code = QrCode::new(uri.as_bytes()).unwrap();
    let n = qr.side as usize;
    assert_eq!(n, code.width() + 8);
    let mut pixels = vec![Color::Light; n * n];
    for (x, y, w) in qr.runs {
        assert!(x >= 4 && y >= 4 && x + w <= qr.side - 4 && y < qr.side - 4);
        let at = y as usize * n + x as usize;
        pixels[at..at + w as usize].fill(Color::Dark);
    }
    let expected = code.to_colors();
    for (i, row) in expected.chunks_exact(code.width()).enumerate() {
        assert_eq!(&pixels[(i + 4) * n + 4..(i + 5) * n - 4], row);
    }
    assert!(PairingQr::new("not a public key").is_err());
}
