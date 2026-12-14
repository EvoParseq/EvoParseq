//! Opt-in setup and aggregate session diagnostics. Selected ICE observations include
//! endpoint addresses; never log identities, credentials, event IDs, relay text, raw SDP or media.
use anyhow::Result;
use std::{future::Future, time::Instant};

pub const TARGET: &str = "evoparseq.connection";
/// A diagnostic correlation token, never used for authentication or routing.
pub(crate) fn trace(session: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(session.as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub async fn step<T>(name: &'static str, operation: impl Future<Output = Result<T>>) -> Result<T> {
    log::info!(target: TARGET, "stage={name} state=started");
    let start = Instant::now();
    finish(name, start, operation.await)
}
pub fn sync_step<T>(name: &'static str, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    log::info!(target: TARGET,"stage={name} state=started");
    finish(name, Instant::now(), operation())
}
fn finish<T>(name: &'static str, start: Instant, result: Result<T>) -> Result<T> {
    let elapsed_ms = start.elapsed().as_millis();
    match result {
        Ok(value) => {
            log::info!(target: TARGET, "stage={name} state=completed elapsed_ms={elapsed_ms}");
            Ok(value)
        }
        Err(error) => {
            observe_error(&error);
            let class = if error.is::<tokio::time::error::Elapsed>() {
                "timeout"
            } else {
                "other"
            };
            log::warn!(target: TARGET, "stage={name} state=failed elapsed_ms={elapsed_ms} error_class={class}");
            // Context retains the original error's type for route policy, but
            // the GUI receives a useful, application-authored outer message.
            Err(error.context(format!("EvoParseq step failed: {name} ({class})")))
        }
    }
}

/// Controlled error identities only; retain the complete original error for callers.
pub(crate) fn observe_error(error: &anyhow::Error) {
    let kind = match error.downcast_ref::<dtls::Error>() {
        Some(dtls::Error::ErrAlertFatalOrClose) => "dtls_alert_or_close",
        Some(dtls::Error::ErrConnClosed) => "dtls_closed",
        Some(dtls::Error::ErrDeadlineExceeded) => "dtls_deadline",
        Some(_) => "dtls_other",
        None if error.is::<tokio::time::error::Elapsed>() => "timeout",
        None => "other",
    };
    #[cfg(windows)]
    let hresult = error
        .downcast_ref::<windows::core::Error>()
        .map(|error| error.code().0 as u32);
    #[cfg(not(windows))]
    let hresult: Option<u32> = None;
    log::warn!(target:TARGET,"failure_kind={kind} hresult={hresult:?}");
}
struct Console;
impl log::Log for Console {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.target() == TARGET && m.level() <= log::Level::Info
    }
    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!(
                "{}",
                serde_json::json!({"level":record.level().as_str(),"message":record.args().to_string()})
            );
        }
    }
    fn flush(&self) { /* stderr output is written immediately; no owned buffer. */
    }
}
pub fn enable_console() -> Result<()> {
    log::set_logger(&Console)
        .map_err(|_| anyhow::anyhow!("A diagnostic logger is already installed"))?;
    log::set_max_level(log::LevelFilter::Info);
    log::info!(target:TARGET,"diagnostic_schema=1 state=enabled");
    Ok(())
}

fn reason(text: &str) -> &'static str {
    match text.split(':').next().unwrap_or("") {
        "auth-required" => "auth-required",
        "rate-limited" => "rate-limited",
        "restricted" => "restricted",
        "blocked" => "blocked",
        "invalid" => "invalid",
        "pow" => "pow",
        _ => "unclassified",
    }
}

/// Observe relay control replies without changing acceptance/retry behavior.
/// Only controlled labels enter the log; arbitrary server text is discarded.
pub(crate) fn relay_control(index: usize, parts: &[serde_json::Value]) {
    let tag = parts.first().and_then(serde_json::Value::as_str);
    match tag {
        Some("OK") if parts.len() == 4 && parts[2].is_boolean() => {
            log::info!(target: TARGET,"relay={index} publication_accepted={} reason_class={}",parts[2].as_bool().unwrap(),reason(parts[3].as_str().unwrap_or("")));
        }
        Some("CLOSED") if parts.len() == 3 => {
            log::warn!(target: TARGET,"relay={index} subscription_closed reason_class={}",reason(parts[2].as_str().unwrap_or("")));
        }
        Some("AUTH") => {
            log::warn!(target: TARGET,"relay={index} auth_challenge_received auth_response_supported=false")
        }
        Some("EOSE") => log::info!(target: TARGET,"relay={index} subscription_eose"),
        Some("NOTICE") => log::warn!(target: TARGET,"relay={index} notice_received"),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attempt_trace_is_stable_bounded_and_does_not_log_the_session() {
        let session = "0123456789abcdef0123456789abcdef";
        let token = trace(session);
        assert_eq!(token.len(), 16);
        assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(token, trace(session));
        assert_ne!(token, trace("1123456789abcdef0123456789abcdef"));
        assert!(!session.contains(&token));
    }
    thread_local! {static RECORDS:std::cell::RefCell<Option<Vec<String>>>=const {std::cell::RefCell::new(None)};}
    struct Capture;
    impl log::Log for Capture {
        fn enabled(&self, m: &log::Metadata<'_>) -> bool {
            m.target() == TARGET && RECORDS.with(|r| r.borrow().is_some())
        }
        fn log(&self, r: &log::Record<'_>) {
            if self.enabled(r.metadata()) {
                RECORDS.with(|records| {
                    records
                        .borrow_mut()
                        .as_mut()
                        .unwrap()
                        .push(r.args().to_string())
                });
            }
        }
        fn flush(&self) {}
    }
    fn capture() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            log::set_logger(&Capture).unwrap();
            log::set_max_level(log::LevelFilter::Info);
        });
        RECORDS.with(|r| *r.borrow_mut() = Some(Vec::new()));
    }
    #[tokio::test]
    async fn stage_context_preserves_error_types_and_success_values() {
        capture();
        assert_eq!(step("synthetic", async { Ok(7) }).await.unwrap(), 7);
        let error = step::<()>("synthetic", async {
            Err(anyhow::anyhow!("private underlying fixture"))
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("synthetic (other)"));
        assert!(!error.to_string().contains("private"));
        let error = step::<()>("synthetic timeout", async {
            Ok(tokio::time::timeout(
                std::time::Duration::from_millis(1),
                std::future::pending::<()>(),
            )
            .await?)
        })
        .await
        .unwrap_err();
        assert!(error.is::<tokio::time::error::Elapsed>());
        assert!(error.to_string().contains("synthetic timeout (timeout)"));
        let error = step::<()>("synthetic ICE", async {
            Err(crate::transport::Unreachable.into())
        })
        .await
        .unwrap_err();
        assert!(error.is::<crate::transport::Unreachable>());
        let messages = RECORDS.with(|r| r.borrow_mut().take().unwrap().join("\n"));
        assert!(messages.contains("state=completed"));
        assert!(messages.contains("error_class=timeout"));
        assert!(!messages.contains("private underlying fixture"));
    }
    #[test]
    fn relay_control_reports_acceptance_auth_and_closure_without_untrusted_text() {
        capture();
        for value in [
            serde_json::json!(["OK", "NEVER_LOG_PRIVATE_VALUE", true, ""]),
            serde_json::json!([
                "OK",
                "NEVER_LOG_PRIVATE_VALUE",
                false,
                "rate-limited: NEVER_LOG_PRIVATE_VALUE"
            ]),
            serde_json::json!([
                "CLOSED",
                "NEVER_LOG_PRIVATE_VALUE",
                "auth-required: NEVER_LOG_PRIVATE_VALUE"
            ]),
            serde_json::json!(["AUTH", "NEVER_LOG_PRIVATE_VALUE"]),
            serde_json::json!(["EOSE", "NEVER_LOG_PRIVATE_VALUE"]),
            serde_json::json!(["NOTICE", "NEVER_LOG_PRIVATE_VALUE"]),
            serde_json::json!(["OK", "NEVER_LOG_PRIVATE_VALUE", "malformed", ""]),
            serde_json::json!(["CLOSED"]),
            serde_json::json!([]),
        ] {
            relay_control(7, value.as_array().unwrap());
        }
        let records = RECORDS.with(|r| r.borrow_mut().take().unwrap());
        assert_eq!(records.len(), 6);
        let messages = records.join("\n");
        assert!(messages.contains("publication_accepted=false reason_class=rate-limited"));
        assert!(messages.contains("subscription_closed reason_class=auth-required"));
        assert!(messages.contains("auth_response_supported=false"));
        assert!(!messages.contains("NEVER_LOG_PRIVATE_VALUE"));
    }
    #[test]
    fn failure_observations_preserve_typed_causes_without_error_payloads() {
        capture();
        for (error, kind) in [
            (dtls::Error::ErrAlertFatalOrClose, "dtls_alert_or_close"),
            (dtls::Error::ErrConnClosed, "dtls_closed"),
            (dtls::Error::ErrDeadlineExceeded, "dtls_deadline"),
            (dtls::Error::ErrCipherSuiteUnset, "dtls_other"),
        ] {
            let error = anyhow::Error::from(error).context("NEVER_LOG_PRIVATE_ERROR");
            observe_error(&error);
            let messages = RECORDS.with(|r| r.borrow().as_ref().unwrap().join("\n"));
            assert!(messages.contains(kind));
            assert!(error.is::<dtls::Error>());
        }
        observe_error(&anyhow::anyhow!("NEVER_LOG_PRIVATE_ERROR"));
        #[cfg(windows)]
        observe_error(
            &windows::core::Error::from_hresult(windows::Win32::Foundation::E_ACCESSDENIED).into(),
        );
        let messages = RECORDS.with(|r| r.borrow_mut().take().unwrap().join("\n"));
        assert!(messages.contains("failure_kind=other"));
        assert!(!messages.contains("NEVER_LOG_PRIVATE_ERROR"));
        #[cfg(windows)]
        assert!(messages.contains("hresult=Some(2147942405)"));
    }
    #[test]
    fn relay_reasons_never_copy_untrusted_payloads() {
        for prefix in [
            "auth-required",
            "rate-limited",
            "restricted",
            "blocked",
            "invalid",
            "pow",
        ] {
            assert_eq!(reason(&format!("{prefix}: private fixture data")), prefix);
        }
        assert_eq!(reason("private fixture data"), "unclassified");
        assert_eq!(reason(""), "unclassified");
    }
    #[test]
    fn synchronous_initialization_keeps_platform_error_identity_and_safe_context() {
        capture();
        assert_eq!(sync_step("synthetic_init", || Ok(9)).unwrap(), 9);
        let error = sync_step::<()>("synthetic_init", || {
            Err(crate::transport::Unreachable.into())
        })
        .unwrap_err();
        assert!(error.is::<crate::transport::Unreachable>());
        assert!(error.to_string().contains("synthetic_init"));
        let records = RECORDS.with(|r| r.borrow_mut().take().unwrap().join("\n"));
        assert!(records.contains("stage=synthetic_init state=failed"));
        assert!(!records.contains("ICE could not establish this route"));
        for target in [TARGET, "dtls"] {
            let metadata = log::Metadata::builder()
                .target(target)
                .level(log::Level::Info)
                .build();
            assert_eq!(log::Log::enabled(&Console, &metadata), target == TARGET);
        }
    }
}
