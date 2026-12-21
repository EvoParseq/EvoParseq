//! Sender-local absolute application deadlines; no cross-machine clock claim.
use anyhow::Result;
use dtls::conn::DTLSConn;
use std::time::{Duration, Instant};

/// Recheck the monotonic deadline on every media wake, even when a busy
/// socket wakes the task before the timer driver processes its expired slot.
#[cfg(any(windows, test))]
pub(crate) async fn media_wake(deadline: Instant) -> Instant {
    use std::future::{poll_fn, Future};
    let now = Instant::now();
    if now >= deadline {
        return now;
    }
    let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
    tokio::pin!(sleep);
    poll_fn(|cx| {
        let now = Instant::now();
        if now >= deadline {
            std::task::Poll::Ready(now)
        } else {
            sleep.as_mut().poll(cx).map(|_| Instant::now())
        }
    })
    .await
}

#[tokio::test]
async fn media_wakes_on_idle_timer_and_on_repoll_before_timer_driver_runs() {
    let due = Instant::now() + Duration::from_millis(2);
    assert!(media_wake(due).await >= due);
    assert!(media_wake(due).await >= due);
    let next = Instant::now() + Duration::from_millis(5);
    let task = media_wake(next);
    tokio::pin!(task);
    // Simulate a busy poll on the single-thread runtime. No timer tick
    // occurs between polls, but the deadline must win over ready input.
    if futures_util::poll!(&mut task).is_pending() {
        std::thread::sleep(Duration::from_millis(8));
        assert!(futures_util::poll!(&mut task).is_ready());
    }
}

/// Anchor small wakeup errors to the scheduled capture, but never issue a
/// catch-up burst after idle capture, reconfiguration or a slow encoder.
#[cfg(any(all(windows, feature = "host-capture"), test))]
pub(crate) fn next_capture(scheduled: Instant, woke: Instant, period: Duration) -> Instant {
    if woke.saturating_duration_since(scheduled) > period / 2 {
        woke + period
    } else {
        scheduled + period
    }
}

#[test]
fn capture_deadlines_do_not_accumulate_sleep_jitter_or_replay_missed_ticks() {
    let start = Instant::now();
    for fps in [60, 90, 120, 144] {
        // Use whole microseconds so the equality check also holds on Windows.
        let period = Duration::from_micros(1_000_000 / fps);
        let mut due = start;
        for tick in 1..=240 {
            let woke = due + Duration::from_micros(450);
            due = next_capture(due, woke, period);
            assert_eq!(due, start + period * tick);
        }
        assert_eq!(next_capture(due, due + period / 2, period), due + period);
        let late = due + period * 4;
        assert_eq!(next_capture(due, late, period), late + period);
        assert_eq!(
            next_capture(late + period, late + period, period),
            late + period * 2
        );
    }
}
pub fn remaining(now: u64, deadline: u64) -> Option<Duration> {
    deadline
        .checked_sub(now)
        .filter(|left| *left > 0)
        .map(Duration::from_micros)
}
pub fn budget(now: u64, deadline: u64) -> Option<u8> {
    remaining(now, deadline).map(|d| d.as_micros().div_ceil(10_000).min(100) as u8)
}
/// Capture timestamps are compared only to the same host's source clock.
/// If that observation is unavailable, retain the bounded queue-entry policy;
/// this does not establish a zero capture age or one-way network latency.
pub fn after_capture(budget: u8, captured: Option<u64>, source_now: Option<u64>) -> Option<u8> {
    let age = captured
        .zip(source_now)
        .and_then(|(capture, now)| now.checked_sub(capture));
    let lifetime = u64::from(budget) * 10_000;
    let remaining = match age {
        Some(age) => lifetime.checked_sub(age)?,
        None => lifetime,
    };
    (remaining > 0).then_some(remaining.div_ceil(10_000) as u8)
}
// Only host media uses this path: its local ICE socket is UDP even when
// the peer reaches TURN over a stream. Never retry a partial stream write.
#[cfg(any(feature = "host-capture", test))]
pub(crate) async fn host_send(conn: &DTLSConn, bytes: &[u8], deadline: Instant) -> Result<bool> {
    retry_datagram(deadline, || send(conn, bytes, deadline)).await
}
#[cfg(any(feature = "host-capture", test))]
async fn retry_datagram<F: std::future::Future<Output = Result<bool>>>(
    deadline: Instant,
    mut send: impl FnMut() -> F,
) -> Result<bool> {
    let first = send().await;
    let transient = first
        .as_ref()
        .err()
        .and_then(|e| e.downcast_ref::<dtls::Error>())
        .and_then(crate::diagnostics::io_cause)
        .is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            )
        });
    if !transient {
        return first;
    }
    tokio::task::yield_now().await;
    if Instant::now() >= deadline {
        return Ok(false);
    }
    let result = send().await;
    log::info!(target:crate::diagnostics::TARGET,"dtls_datagram_retry delivered={}",matches!(result,Ok(true)));
    result
}
pub async fn send(conn: &DTLSConn, bytes: &[u8], deadline: Instant) -> Result<bool> {
    match conn
        .write_deadline(bytes, tokio::time::Instant::from_std(deadline))
        .await
    {
        Ok(_) => Ok(true),
        Err(dtls::Error::ErrDeadlineExceeded) => Ok(false),
        Err(error) => {
            crate::diagnostics::transport_error("deadline_write", &error);
            Err(error.into())
        }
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
    async fn udp_retry_is_bounded_and_preserves_terminal_errors() {
        for (kind, expired, second_error, expected) in [
            (std::io::ErrorKind::Interrupted, false, false, Some(true)),
            (std::io::ErrorKind::WouldBlock, true, false, Some(false)),
            (std::io::ErrorKind::WouldBlock, false, true, None),
            (std::io::ErrorKind::ConnectionReset, false, false, None),
        ] {
            let mut calls = 0;
            let deadline = Instant::now() + Duration::from_secs(u64::from(!expired));
            let result = retry_datagram(deadline, || {
                calls += 1;
                std::future::ready(if calls == 1 || second_error {
                    Err(
                        dtls::Error::Util(webrtc_util::Error::from(std::io::Error::from(kind)))
                            .into(),
                    )
                } else {
                    Ok(true)
                })
            })
            .await;
            assert_eq!(result.ok(), expected);
            assert_eq!(
                calls,
                if expired || kind == std::io::ErrorKind::ConnectionReset {
                    1
                } else {
                    2
                }
            );
        }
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
    #[test]
    fn known_capture_age_consumes_the_same_budget_without_inventing_missing_clock_data() {
        assert_eq!(after_capture(10, Some(1000), Some(21_000)), Some(8));
        assert_eq!(after_capture(10, Some(1000), Some(101_000)), None);
        assert_eq!(after_capture(10, Some(1000), Some(201_000)), None);
        assert_eq!(after_capture(10, None, Some(21_000)), Some(10));
        assert_eq!(after_capture(10, Some(1000), None), Some(10));
        assert_eq!(after_capture(10, Some(1000), Some(999)), Some(10));
        assert_eq!(after_capture(0, None, None), None);
    }
}
