//! Bounded, extensible capability messages. Optional unknown TLVs are skipped;
//! unknown mandatory fields/features fail closed. No dynamic code loading.
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const H264: u16 = 1;
pub const HEVC: u16 = 2;
pub const AV1: u16 = 3;
pub const FEATURE_SUBFRAME_HEVC: u16 = 1;
pub const FEATURE_ADAPTIVE: u16 = 2;
pub const FEATURE_TRICKLE: u16 = 3;
pub const FEATURE_SESSION_CHANNELS: u16 = 4;
pub const FEATURE_ABSOLUTE: u16 = 5;
pub const FEATURE_CURSOR: u16 = 6;
pub const FEATURE_VIDEO_CONFIGURATION: u16 = 7;
pub const FEATURE_CLIPBOARD: u16 = 9;
pub const FEATURE_TIMED_AUDIO: u16 = 8;
pub const FEATURE_LINK: u16 = 10;
pub const FEATURE_STRIPED_FEC: u16 = 11;
pub const FEATURE_DISPLAYS: u16 = 12;
const MAX_ITEMS: usize = 32;
const MAX_HELLO: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Feature {
    pub id: u16,
    pub required: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub major: u8,
    pub minor: u8,
    pub codecs: Vec<u16>,
    pub features: Vec<Feature>,
    pub max_datagram: u16,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Agreed {
    pub codec: u16,
    pub features: Vec<u16>,
    pub max_datagram: u16,
}
impl Hello {
    pub fn implemented() -> Self {
        Self {
            major: crate::protocol::VERSION,
            minor: 1,
            codecs: vec![H264, HEVC, AV1],
            features: vec![
                Feature {
                    id: FEATURE_ADAPTIVE,
                    required: true,
                },
                Feature {
                    id: FEATURE_TRICKLE,
                    required: true,
                },
                Feature {
                    id: FEATURE_SESSION_CHANNELS,
                    required: true,
                },
                Feature {
                    id: FEATURE_ABSOLUTE,
                    required: false,
                },
                Feature {
                    id: FEATURE_CURSOR,
                    required: true,
                },
                Feature {
                    id: FEATURE_VIDEO_CONFIGURATION,
                    required: true,
                },
                Feature {
                    id: FEATURE_TIMED_AUDIO,
                    required: true,
                },
                Feature {
                    id: FEATURE_CLIPBOARD,
                    required: true,
                },
                Feature {
                    id: FEATURE_LINK,
                    required: false,
                },
                Feature {
                    id: FEATURE_STRIPED_FEC,
                    required: false,
                },
                #[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
                Feature {
                    id: FEATURE_DISPLAYS,
                    required: false,
                },
            ],
            max_datagram: crate::protocol::MAX_DATAGRAM as u16,
        }
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.major == crate::protocol::VERSION,
            "incompatible EvoParseq major version"
        );
        ensure!(
            !self.codecs.is_empty()
                && self.codecs.len() <= MAX_ITEMS
                && self.features.len() <= MAX_ITEMS,
            "invalid capability count"
        );
        ensure!(
            (576..=crate::protocol::MAX_DATAGRAM as u16).contains(&self.max_datagram),
            "invalid datagram budget"
        );
        let codecs: BTreeSet<_> = self.codecs.iter().copied().collect();
        let features: BTreeSet<_> = self.features.iter().map(|f| f.id).collect();
        ensure!(
            !codecs.contains(&0) && codecs.len() == self.codecs.len(),
            "invalid codec identifiers"
        );
        ensure!(
            !features.contains(&0) && features.len() == self.features.len(),
            "invalid feature identifiers"
        );
        ensure!(
            !features.contains(&FEATURE_SUBFRAME_HEVC) || codecs.contains(&HEVC),
            "subframe HEVC requires an HEVC codec backend"
        );
        Ok(())
    }
    pub fn negotiate(&self, peer: &Self, codec: u16) -> Result<Agreed> {
        self.validate()?;
        peer.validate()?;
        ensure!(
            self.codecs.contains(&codec) && peer.codecs.contains(&codec),
            "requested codec not mutually supported"
        );
        for (one, other) in [(self, peer), (peer, self)] {
            ensure!(
                !one.features
                    .iter()
                    .any(|f| f.required && !other.features.iter().any(|p| p.id == f.id)),
                "required feature not supported by peer"
            );
        }
        let features: Vec<_> = self
            .features
            .iter()
            .filter(|f| peer.features.iter().any(|p| p.id == f.id))
            .map(|f| f.id)
            .collect();
        if codec != HEVC {
            ensure!(
                !self
                    .features
                    .iter()
                    .chain(&peer.features)
                    .any(|f| f.id == FEATURE_SUBFRAME_HEVC && f.required),
                "required subframe HEVC is incompatible with selected codec"
            );
        }
        let features = features
            .into_iter()
            .filter(|id| *id != FEATURE_SUBFRAME_HEVC || codec == HEVC)
            .collect();
        Ok(Agreed {
            codec,
            features,
            max_datagram: self.max_datagram.min(peer.max_datagram),
        })
    }
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let mut out = vec![self.major, self.minor];
        let mut append = |kind: u8, required: bool, data: &[u8]| {
            out.extend_from_slice(&[kind, u8::from(required)]);
            out.extend_from_slice(&(data.len() as u16).to_be_bytes());
            out.extend_from_slice(data);
        };
        let codecs: Vec<_> = self.codecs.iter().flat_map(|c| c.to_be_bytes()).collect();
        append(1, true, &codecs);
        append(2, true, &self.max_datagram.to_be_bytes());
        for feature in &self.features {
            append(
                3,
                false,
                &[
                    feature.id.to_be_bytes()[0],
                    feature.id.to_be_bytes()[1],
                    u8::from(feature.required),
                ],
            );
        }
        Ok(out)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!((2..=MAX_HELLO).contains(&bytes.len()), "invalid hello size");
        let mut hello = Self {
            major: bytes[0],
            minor: bytes[1],
            codecs: vec![],
            features: vec![],
            max_datagram: 0,
        };
        let mut offset = 2;
        let mut saw_codecs = false;
        let mut saw_mtu = false;
        while offset < bytes.len() {
            ensure!(bytes.len() - offset >= 4, "truncated extension header");
            let kind = bytes[offset];
            let required = bytes[offset + 1];
            ensure!(required <= 1, "invalid extension flags");
            let length = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]) as usize;
            offset += 4;
            ensure!(
                length <= bytes.len() - offset,
                "truncated extension payload"
            );
            let data = &bytes[offset..offset + length];
            offset += length;
            match kind {
                1 => {
                    ensure!(
                        !saw_codecs && length.is_multiple_of(2) && length <= MAX_ITEMS * 2,
                        "invalid codecs field"
                    );
                    saw_codecs = true;
                    hello.codecs = data
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|p| u16::from_be_bytes([p[0], p[1]]))
                        .collect();
                }
                2 => {
                    ensure!(!saw_mtu && length == 2, "invalid datagram field");
                    saw_mtu = true;
                    hello.max_datagram = u16::from_be_bytes([data[0], data[1]]);
                }
                3 => {
                    ensure!(
                        length == 3 && data[2] <= 1 && hello.features.len() < MAX_ITEMS,
                        "invalid feature field"
                    );
                    hello.features.push(Feature {
                        id: u16::from_be_bytes([data[0], data[1]]),
                        required: data[2] != 0,
                    });
                }
                _ if required == 0 => {}
                _ => bail!("unknown mandatory extension"),
            }
        }
        ensure!(saw_codecs && saw_mtu, "missing mandatory capability field");
        hello.validate()?;
        Ok(hello)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn additive_extensions_and_unknown_codecs_do_not_break_old_peers() {
        let old = Hello::implemented();
        let mut future = old.clone();
        future.minor = 9;
        future.codecs.push(999);
        future.features.push(Feature {
            id: 700,
            required: false,
        });
        assert_eq!(
            future.negotiate(&old, H264).unwrap(),
            Agreed {
                codec: H264,
                features: vec![
                    FEATURE_ADAPTIVE,
                    FEATURE_TRICKLE,
                    FEATURE_SESSION_CHANNELS,
                    FEATURE_ABSOLUTE,
                    FEATURE_CURSOR,
                    FEATURE_VIDEO_CONFIGURATION,
                    FEATURE_TIMED_AUDIO,
                    FEATURE_CLIPBOARD,
                    FEATURE_LINK,
                    FEATURE_STRIPED_FEC,
                    #[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
                    FEATURE_DISPLAYS
                ],
                max_datagram: 1100
            }
        );
        assert!(future.negotiate(&old, 999).is_err());
        let mut wire = future.encode().unwrap();
        wire.extend_from_slice(&[222, 0, 0, 3, 1, 2, 3]);
        assert_eq!(Hello::decode(&wire).unwrap(), future);
        let flags = wire.len() - 6;
        wire[flags] = 1;
        assert!(Hello::decode(&wire).is_err());
        future.features.last_mut().unwrap().required = true;
        assert!(future.negotiate(&old, H264).is_err());
        assert!(old.negotiate(&future, H264).is_err());
        let mut peer = future.clone();
        peer.max_datagram = 576;
        assert_eq!(
            future.negotiate(&peer, H264).unwrap().features,
            vec![
                FEATURE_ADAPTIVE,
                FEATURE_TRICKLE,
                FEATURE_SESSION_CHANNELS,
                FEATURE_ABSOLUTE,
                FEATURE_CURSOR,
                FEATURE_VIDEO_CONFIGURATION,
                FEATURE_TIMED_AUDIO,
                FEATURE_CLIPBOARD,
                FEATURE_LINK,
                FEATURE_STRIPED_FEC,
                #[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
                FEATURE_DISPLAYS,
                700
            ]
        );
        assert_eq!(future.negotiate(&peer, H264).unwrap().max_datagram, 576);
    }
    #[test]
    fn malformed_duplicates_missing_and_incompatible_capabilities_are_rejected() {
        let h = Hello::implemented();
        let wire = h.encode().unwrap();
        assert_eq!(Hello::decode(&wire).unwrap(), h);
        for length in 0..wire.len() {
            if matches!(length, 74 | 81 | 88) {
                // All mandatory fields are complete at the legacy boundary.
                let legacy = Hello::decode(&wire[..length]).unwrap();
                assert_eq!(legacy.encode().unwrap(), wire[..length]);
                let agreed = h.negotiate(&legacy, H264).unwrap();
                assert_eq!(agreed, legacy.negotiate(&h, H264).unwrap());
                assert_eq!(agreed.features.contains(&FEATURE_LINK), length >= 81);
                assert_eq!(agreed.features.contains(&FEATURE_STRIPED_FEC), length == 88);
                assert!(!agreed.features.contains(&FEATURE_DISPLAYS));
            } else if matches!(length, 18 | 25 | 32 | 39 | 46 | 53 | 60 | 67) {
                let prefix = Hello::decode(&wire[..length]).unwrap();
                assert!(h.negotiate(&prefix, H264).is_err());
            } else {
                assert!(Hello::decode(&wire[..length]).is_err());
            }
        }
        for field in [
            Hello {
                major: 255,
                ..h.clone()
            },
            Hello {
                codecs: vec![],
                ..h.clone()
            },
            Hello {
                codecs: vec![0],
                ..h.clone()
            },
            Hello {
                codecs: vec![1, 1],
                ..h.clone()
            },
            Hello {
                max_datagram: 0,
                ..h.clone()
            },
            Hello {
                max_datagram: 1101,
                ..h.clone()
            },
            Hello {
                features: vec![Feature {
                    id: 0,
                    required: false,
                }],
                ..h.clone()
            },
            Hello {
                features: vec![
                    Feature {
                        id: 700,
                        required: false
                    };
                    2
                ],
                ..h.clone()
            },
            Hello {
                codecs: vec![H264],
                features: vec![Feature {
                    id: FEATURE_SUBFRAME_HEVC,
                    required: false,
                }],
                ..h.clone()
            },
            Hello {
                codecs: (1..=33).collect(),
                ..h.clone()
            },
        ] {
            assert!(field.validate().is_err());
            assert!(field.encode().is_err());
        }
        let mut duplicate = wire.clone();
        duplicate.extend_from_slice(&wire[2..12]);
        assert!(Hello::decode(&duplicate).is_err());
        let mut duplicate = wire.clone();
        duplicate.extend_from_slice(&wire[12..]);
        assert!(Hello::decode(&duplicate).is_err());
        for tail in [
            &[3, 0, 0, 1, 0][..],
            &[3, 0, 0, 3, 0, 1, 2][..],
            &[99, 2, 0, 0][..],
        ] {
            let mut bad = wire.clone();
            bad.extend_from_slice(tail);
            assert!(Hello::decode(&bad).is_err());
        }
        assert!(Hello::decode(&vec![0; 1025]).is_err());
        let subframe = Hello {
            codecs: vec![HEVC],
            features: vec![Feature {
                id: FEATURE_SUBFRAME_HEVC,
                required: true,
            }],
            ..h
        };
        assert_eq!(
            Hello::decode(&subframe.encode().unwrap()).unwrap(),
            subframe
        );
        let mut both = subframe.clone();
        both.codecs.push(H264);
        assert!(both.negotiate(&both, H264).is_err());
        both.features[0].required = false;
        assert!(both.negotiate(&both, H264).unwrap().features.is_empty());
        assert_eq!(
            both.negotiate(&both, HEVC).unwrap().features,
            vec![FEATURE_SUBFRAME_HEVC]
        );
    }
}
