//! Sender-local absolute application deadlines; no cross-machine clock claim.
use anyhow::Result;
use dtls::conn::DTLSConn;
use std::time::{Duration, Instant};
pub fn remaining(now: u64, deadline: u64) -> Option<Duration> {
    deadline
        .checked_sub(now)
        .filter(|left| *left > 0)
        .map(Duration::from_micros)
}
pub fn budget(now: u64, deadline: u64) -> Option<u8> {
    remaining(now, deadline).map(|d| d.as_micros().div_ceil(10_000).min(100) as u8)
}
pub async fn send(conn: &DTLSConn, bytes: &[u8], deadline: Instant) -> Result<bool> {
    match conn
        .write_deadline(bytes, tokio::time::Instant::from_std(deadline))
        .await
    {
        Ok(_) => Ok(true),
        Err(dtls::Error::ErrDeadlineExceeded) => Ok(false),
        Err(error) => Err(error.into()),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    #[test]
    fn expiry_has_no_minimum_timeout_or_unsigned_wrap() {
        assert_eq!(remaining(10, 11), Some(Duration::from_micros(1)));
        assert_eq!(remaining(10, 10), None);
        assert_eq!(remaining(11, 10), None);
        assert_eq!(remaining(u64::MAX, u64::MAX), None);
    }
    #[tokio::test]
    async fn encrypted_backpressure_discards_expired_queued_data_without_breaking_connection() {
        // In-memory bounded transport and ephemeral test certificates only.
        let (a, b) = webrtc_util::conn::conn_pipe::pipe();
        let config = || dtls::config::Config {
            certificates: vec![dtls::crypto::Certificate::generate_self_signed(vec![
                "fixture.invalid".into(),
            ])
            .unwrap()],
            insecure_skip_verify: true,
            ..Default::default()
        };
        let (a, b) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                DTLSConn::new(Arc::new(a), config(), true, None),
                DTLSConn::new(Arc::new(b), config(), false, None)
            )
        })
        .await
        .unwrap();
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(!send(
            &a,
            b"already expired",
            Instant::now() - Duration::from_millis(1)
        )
        .await
        .unwrap());
        let mut blocked = false;
        for n in 0..64u8 {
            if !send(&a, &[n], Instant::now() + Duration::from_millis(30))
                .await
                .unwrap()
            {
                blocked = true;
                break;
            }
        }
        assert!(
            blocked,
            "fixture must exert real bounded carrier backpressure"
        );
        assert!(!send(
            &a,
            b"expired in outgoing queue",
            Instant::now() + Duration::from_millis(20)
        )
        .await
        .unwrap());
        let mut packet = [0; 1100];
        while let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(60), b.read(&mut packet, None)).await
        {
            assert_ne!(&packet[..n], b"expired in outgoing queue");
            assert_ne!(&packet[..n], b"already expired");
        }
        assert!(send(&a, b"fresh", Instant::now() + Duration::from_secs(1))
            .await
            .unwrap());
        let n = tokio::time::timeout(Duration::from_secs(1), b.read(&mut packet, None))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&packet[..n], b"fresh");
        a.close().await.unwrap();
        b.close().await.unwrap();
    }
}
