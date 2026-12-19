//! Legacy desktop timing and Android status adapter for the shared startup model.
#[path = "../../shared/src/stream_loading.rs"]
mod model;
pub use model::*;
use std::time::Instant;

pub const FRAME_MS: u64 = 15;
pub const STATUS_POLL_MS: u64 = 50;

impl Loading {
    /// Existing Android status boundary; startup/terminal interpretation and
    /// presentation values stay in Rust, never in the Compose presentation.
    pub fn annotate_status(&mut self, report: &mut serde_json::Value, stopped: bool, now: Instant) {
        if stopped
            || report["ended"] == true
            || report.get("error").is_some()
            || report["video"]["submitted"]
                .as_u64()
                .is_some_and(|count| count > 0)
        {
            self.finish();
        }
        report["loading"] = self
            .frame(now)
            .map(|frame| {
                serde_json::json!({
                    "angle": frame.angle.to_degrees(), "scale": frame.scale,
                    "text": frame.text, "animated": frame.animated,
                    "size": SIZE, "text_offset": TEXT_OFFSET, "font_size": FONT_SIZE,
                    "poll_ms": if frame.animated { STATUS_POLL_MS } else { 500 },
                })
            })
            .unwrap_or(serde_json::Value::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_boundary_uses_actual_surface_output_and_terminal_evidence() {
        let now = Instant::now();
        let mut loading = Loading::new(now);
        let mut report = serde_json::json!({"state":"Connecting…", "ended":false});
        loading.annotate_status(&mut report, false, now);
        assert_eq!(report["loading"]["poll_ms"], STATUS_POLL_MS);
        assert_eq!(report["loading"]["size"], SIZE);
        assert_eq!(report["loading"]["font_size"], FONT_SIZE);
        assert_eq!(report["loading"]["text_offset"], TEXT_OFFSET);
        assert_eq!(report["loading"]["angle"], 0.);
        assert_eq!(report["loading"]["animated"], true);
        loading.annotate_status(&mut report, false, now + MAX_WAIT);
        assert_eq!(report["loading"]["poll_ms"], 500);
        assert_eq!(report["loading"]["animated"], false);
        for (mut terminal, stopped) in [
            (serde_json::json!({"ended":true}), false),
            (serde_json::json!({"error":"fixture failure"}), false),
            (serde_json::json!({"video":{"submitted":1}}), false),
            (serde_json::json!({"ended":false}), true),
        ] {
            let mut loading = Loading::new(now);
            loading.annotate_status(&mut terminal, stopped, now);
            assert!(terminal["loading"].is_null());
            let mut fresh_report = serde_json::json!({"video":{"submitted":0}});
            loading.annotate_status(&mut fresh_report, false, now);
            assert!(fresh_report["loading"].is_null());
        }
        let mut no_evidence = serde_json::json!({"state":"Streaming","video":{"submitted":0}});
        Loading::new(now).annotate_status(&mut no_evidence, false, now);
        assert_eq!(no_evidence["loading"]["animated"], true);
    }
}
