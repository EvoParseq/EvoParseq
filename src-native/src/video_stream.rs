//! Temporary metadata adapter for the earlier application fixtures only.
//! The independent client imports the codec-only shared parser directly.
#[path = "../../shared/src/video_stream.rs"]
mod codec;
pub use codec::*;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VideoProtocol {
    pub version: u32,
    pub message_size: u32,
    pub version_offset: u32,
    pub flag_offset: u32,
}

#[derive(Clone, Default, Serialize)]
pub struct Snapshot {
    #[serde(flatten)]
    inner: codec::Snapshot,
    pub metadata_messages: u64,
    pub key_chunks_announced: u64,
    pub delta_chunks_announced: u64,
    pub protocol_changes: u64,
}
impl std::ops::Deref for Snapshot {
    type Target = codec::Snapshot;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
#[derive(Default)]
struct Counters {
    metadata_messages: u64,
    key_chunks_announced: u64,
    delta_chunks_announced: u64,
    protocol_changes: u64,
}
#[derive(Default)]
pub struct Inspector {
    codec: codec::Inspector,
    protocol: Option<VideoProtocol>,
    headers_seen: bool,
    next_key: bool,
    report: Counters,
}
impl Inspector {
    pub fn enable_hevc(&mut self, enabled: bool) {
        self.codec.enable_hevc(enabled);
    }
    pub fn configure(&mut self, protocol: VideoProtocol) {
        if self.protocol.as_ref() == Some(&protocol) {
            return;
        }
        let changes = self
            .report
            .protocol_changes
            .saturating_add(u64::from(self.protocol.is_some()));
        let hevc = self.codec.snapshot().hevc_advertised;
        *self = Self {
            protocol: Some(protocol),
            report: Counters {
                protocol_changes: changes,
                ..Default::default()
            },
            ..Default::default()
        };
        self.codec.enable_hevc(hevc);
    }
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            inner: self.codec.snapshot(),
            metadata_messages: self.report.metadata_messages,
            key_chunks_announced: self.report.key_chunks_announced,
            delta_chunks_announced: self.report.delta_chunks_announced,
            protocol_changes: self.report.protocol_changes,
        }
    }
    pub fn receive(&mut self, bytes: &[u8]) -> Option<PacketInfo> {
        if let Some(protocol) = &self.protocol {
            let word = |offset: u32| -> Option<u32> {
                let start = usize::try_from(offset).ok()?;
                Some(u32::from_le_bytes(
                    bytes.get(start..start.checked_add(4)?)?.try_into().ok()?,
                ))
            };
            if bytes.len() == protocol.message_size as usize
                && word(protocol.version_offset) == Some(protocol.version)
            {
                if let Some(flags) = word(protocol.flag_offset) {
                    self.headers_seen = true;
                    self.next_key = flags & 2 != 0;
                    self.report.metadata_messages = self.report.metadata_messages.saturating_add(1);
                    return None;
                }
            }
        }
        let announced_key = !self.headers_seen || self.next_key;
        self.next_key = false;
        if announced_key {
            self.report.key_chunks_announced = self.report.key_chunks_announced.saturating_add(1);
        } else {
            self.report.delta_chunks_announced =
                self.report.delta_chunks_announced.saturating_add(1);
        }
        self.codec.receive(bytes)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn protocol() -> VideoProtocol {
        VideoProtocol {
            version: 0,
            message_size: 11,
            version_offset: 0,
            flag_offset: 4,
        }
    }
    fn metadata(key: bool) -> Vec<u8> {
        let mut v = vec![0; 11];
        v[4] = if key { 2 } else { 0 };
        v
    }
    const KEY: &[u8] = &[
        0, 0, 0, 1, 0x67, 100, 0, 40, 0x80, 0, 0, 1, 0x68, 0x80, 0, 0, 0, 1, 0x65, 0x80,
    ];
    #[test]
    fn pinned_headers_do_not_enter_encoded_stream_and_key_flag_is_consumed() {
        let mut inspector = Inspector::default();
        inspector.configure(protocol());
        let _ = inspector.receive(&metadata(true));
        let _ = inspector.receive(KEY);
        let _ = inspector.receive(&[0, 0, 1, 0x41, 0x80]);
        let s = inspector.snapshot();
        assert_eq!(
            (
                s.metadata_messages,
                s.encoded_messages,
                s.key_chunks_announced,
                s.delta_chunks_announced
            ),
            (1, 2, 1, 1)
        );
        assert_eq!((s.annex_b_messages, s.idr_messages), (2, 1));
        assert!(s.parameter_sets_and_idr_observed);
        assert_eq!(s.sps_profile_idc, Some(100));
        assert_eq!(s.sps_level_idc, Some(40));
        assert!(!serde_json::to_string(&s).unwrap().contains("payload"));
    }
    #[test]
    fn headerless_key_fallback_matches_pinned_client_without_claiming_idr() {
        let mut inspector = Inspector::default();
        inspector.configure(protocol());
        let _ = inspector.receive(&[0, 0, 1, 0x41, 0x80]);
        let _ = inspector.receive(&[0, 0, 1, 0x41, 0x80]);
        let s = inspector.snapshot();
        assert_eq!(s.key_chunks_announced, 2);
        assert_eq!(s.idr_messages, 0);
        assert!(!s.parameter_sets_and_idr_observed);
    }
    #[test]
    fn repeated_configuration_preserves_state_and_changed_protocol_resets_it() {
        let mut inspector = Inspector::default();
        inspector.configure(protocol());
        let _ = inspector.receive(KEY);
        inspector.configure(protocol());
        assert_eq!(inspector.snapshot().idr_messages, 1);
        let mut p = protocol();
        p.version = 1;
        inspector.configure(p);
        assert_eq!(inspector.snapshot().protocol_changes, 1);
        assert_eq!(inspector.snapshot().idr_messages, 0);
    }
    #[test]
    fn invalid_offsets_and_wrong_version_never_panic_or_match_metadata() {
        let mut inspector = Inspector::default();
        let mut p = protocol();
        p.flag_offset = u32::MAX;
        inspector.configure(p);
        let _ = inspector.receive(&metadata(true));
        assert_eq!(inspector.snapshot().metadata_messages, 0);
        inspector.configure(protocol());
        let mut v = metadata(true);
        v[0] = 3;
        let _ = inspector.receive(&v);
        assert_eq!(inspector.snapshot().metadata_messages, 0);
    }
    #[test]
    fn metadata_reconfiguration_preserves_codec_advertisement_and_flat_snapshot() {
        let mut inspector = Inspector::default();
        inspector.enable_hevc(true);
        inspector.configure(protocol());
        let _ = inspector.receive(KEY);
        let snapshot = serde_json::to_value(inspector.snapshot()).unwrap();
        assert_eq!(snapshot["hevc_advertised"], true);
        assert_eq!(snapshot["encoded_messages"], 1);
        assert_eq!(snapshot["metadata_messages"], 0);
        assert!(snapshot.get("codec").is_some());
    }
}
