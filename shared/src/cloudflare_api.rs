//! Bounded credential-service exchange shared by native clients; no profile/UI.
use anyhow::{bail, Result};
use std::time::Duration;
use zeroize::Zeroizing;

pub(crate) async fn request(endpoint: &str, token: &str, ttl: u32) -> Result<Zeroizing<Vec<u8>>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("EvoParseq/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let mut response = client
        .post(endpoint)
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&serde_json::json!({"ttl":ttl}))?)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Cannot reach Cloudflare TURN credential service"))?;
    if !response.status().is_success() {
        bail!(
            "Cloudflare TURN credentials could not be generated (HTTP {})",
            response.status().as_u16()
        );
    }
    let mut raw = Zeroizing::new(Vec::new());
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("Cannot read Cloudflare response"))?
    {
        if raw.len() + chunk.len() > 1048576 {
            bail!("Cloudflare response exceeds 1 MiB");
        }
        raw.extend_from_slice(&chunk);
    }
    Ok(raw)
}
