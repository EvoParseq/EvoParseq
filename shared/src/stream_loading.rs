//! Bounded, presentation-only startup indication. Never changes transport timers.
use std::time::{Duration, Instant};

pub const SIZE: f32 = 96.;
const FPS: u128 = 60;
pub const REDRAW: Duration = Duration::from_nanos(1_000_000_000_u64.div_ceil(FPS as u64));
// The desktop adapters draw these same paths into their existing window.
// Coordinates use the original 128-unit EvoParseq SVG view box.
pub type Point = (f32, f32);
pub enum Segment {
    Line(Point),
    Curve(Point, Point, Point),
}
pub struct Layer {
    pub rgb: [u8; 3],
    pub start: Point,
    pub segments: &'static [Segment],
}
pub const ART: [Layer; 4] = {
    use Segment::{Curve, Line};
    const K: f32 = 27. * 0.552_284_8;
    [
        Layer {
            rgb: [16, 36, 61],
            start: (35., 8.),
            segments: &[
                Line((93., 8.)),
                Curve((93. + K, 8.), (120., 35. - K), (120., 35.)),
                Line((120., 93.)),
                Curve((120., 93. + K), (93. + K, 120.), (93., 120.)),
                Line((35., 120.)),
                Curve((35. - K, 120.), (8., 93. + K), (8., 93.)),
                Line((8., 35.)),
                Curve((8., 35. - K), (35. - K, 8.), (35., 8.)),
            ],
        },
        Layer {
            rgb: [59, 130, 246],
            start: (57., 25.),
            segments: &[
                Line((57., 44.)),
                Line((42., 53.)),
                Line((42., 75.)),
                Line((57., 84.)),
                Line((57., 103.)),
                Line((26., 85.)),
                Line((26., 43.)),
            ],
        },
        Layer {
            rgb: [99, 216, 255],
            start: (71., 25.),
            segments: &[
                Line((71., 44.)),
                Line((86., 53.)),
                Line((86., 75.)),
                Line((71., 84.)),
                Line((71., 103.)),
                Line((102., 85.)),
                Line((102., 43.)),
            ],
        },
        Layer {
            rgb: [230, 247, 255],
            start: (64., 54.),
            segments: &[Line((74., 64.)), Line((64., 74.)), Line((54., 64.))],
        },
    ]
};
pub const FONT_SIZE: f32 = 14.;
pub const TEXT_OFFSET: f32 = 88.;
pub const MAX_WAIT: Duration = Duration::from_secs(120);
const LOADING: &str = "Waiting for video…";
const STALLED: &str =
    "Video has not started. The connection may be stalled.\nDisconnect and try again.";

pub struct Loading {
    started: Instant,
    last_slot: u128,
    finished: bool,
    animation_unavailable: bool,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub angle: f32,
    pub scale: f32,
    pub animated: bool,
    pub text: &'static str,
}
impl Loading {
    pub fn new(now: Instant) -> Self {
        Self {
            started: now,
            last_slot: 0,
            finished: false,
            animation_unavailable: false,
        }
    }
    /// Request at most one redraw per 60 Hz slot, skipping missed slots.
    pub fn tick(&mut self, now: Instant) -> bool {
        let slot = now.saturating_duration_since(self.started).as_nanos() * FPS / 1_000_000_000;
        if slot <= self.last_slot || self.finished || self.animation_unavailable {
            return false;
        }
        self.last_slot = slot;
        true
    }
    /// Keep a failed animation static until a new session owns a new Loading.
    pub fn disable_animation(&mut self) {
        self.animation_unavailable = true;
    }
    pub fn finish(&mut self) {
        self.finished = true;
    }
    pub fn frame(&self, now: Instant) -> Option<Frame> {
        if self.finished {
            return None;
        }
        // No animation timer means no guaranteed deadline repaint. Show all
        // actionable waiting/stall guidance immediately and keep it static.
        if self.animation_unavailable {
            return Some(Frame {
                angle: 0., scale: 1., animated: false,
                text: "Video has not started. Loading animation is unavailable.\nIf the connection is stalled, disconnect and try again.",
            });
        }
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed >= MAX_WAIT {
            return Some(Frame {
                angle: 0.,
                scale: 1.,
                animated: false,
                text: STALLED,
            });
        }
        let seconds = elapsed.as_secs_f32();
        Some(Frame {
            angle: seconds.rem_euclid(4.) / 4. * std::f32::consts::TAU,
            scale: 1. - 0.06 * (seconds / 3. * std::f32::consts::TAU).cos(),
            animated: true,
            text: LOADING,
        })
    }
}
impl Frame {
    /// Top-left, top-right and bottom-left for the documented image transform.
    /// Desktop adapters use the same logical size, centre and rotation.
    pub fn corners(self, center: [f32; 2]) -> [[f32; 2]; 3] {
        let half = SIZE * self.scale / 2.;
        let (sin, cos) = self.angle.sin_cos();
        [[-half, -half], [half, -half], [-half, half]]
            .map(|[x, y]| [center[0] + x * cos - y * sin, center[1] + x * sin + y * cos])
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cadence_skips_missed_ticks_without_accelerating_motion() {
        let start = Instant::now();
        let mut loading = Loading::new(start);
        let ticks = (1..=1000)
            .filter(|ms| loading.tick(start + Duration::from_millis(*ms)))
            .count();
        assert_eq!(ticks, 60);
        let late = start + Duration::from_secs(3);
        assert!(loading.tick(late));
        assert!(!loading.tick(late));
        let f = loading.frame(late).unwrap();
        assert!((f.angle - 3. * std::f32::consts::FRAC_PI_2).abs() < 0.0001);
        assert!((f.scale - 0.94).abs() < 0.0001);
        loading.finish();
        assert!(!loading.tick(late + Duration::from_secs(1)));
    }
    #[test]
    fn startup_rotates_and_pulses_with_bounded_shared_geometry() {
        let start = Instant::now();
        let loading = Loading::new(start);
        let first = loading.frame(start).unwrap();
        assert_eq!(first.angle, 0.);
        assert!((first.scale - 0.94).abs() < 0.0001);
        for ms in (0..120_000).step_by(50) {
            let f = loading.frame(start + Duration::from_millis(ms)).unwrap();
            assert!(f.animated && f.angle >= 0. && f.angle < std::f32::consts::TAU);
            assert!(f.scale >= 0.9399 && f.scale <= 1.0601);
            let [a, b, c] = f.corners([320., 240.]);
            assert!(((b[0] + c[0]) / 2. - 320.).abs() < 0.001);
            assert!(((b[1] + c[1]) / 2. - 240.).abs() < 0.001);
            assert!(((b[0] - a[0]).hypot(b[1] - a[1]) - SIZE * f.scale).abs() < 0.001);
        }
        assert!(
            loading
                .frame(start + Duration::from_millis(1500))
                .unwrap()
                .scale
                > first.scale
        );
        assert!(
            (loading.frame(start + Duration::from_secs(1)).unwrap().angle
                - std::f32::consts::FRAC_PI_2)
                .abs()
                < 0.0001
        );
        assert_eq!(loading.frame(start + Duration::from_secs(12)), Some(first));
        assert_eq!(loading.frame(start - Duration::from_secs(1)), Some(first));
    }
    #[test]
    fn unavailable_animation_is_static_without_inventing_a_connection_failure() {
        let now = Instant::now();
        let mut loading = Loading::new(now);
        loading.disable_animation();
        let frame = loading.frame(now).unwrap();
        assert!(!frame.animated);
        assert_eq!(frame.angle, 0.);
        assert_eq!(frame.scale, 1.);
        assert!(frame.text.contains("animation is unavailable"));
        assert_eq!(loading.frame(now + MAX_WAIT), Some(frame));
        loading.finish();
        assert!(loading.frame(now).is_none());
    }
    #[test]
    fn deadline_is_static_and_late_video_or_terminal_events_remove_it() {
        let start = Instant::now();
        for elapsed in [MAX_WAIT, MAX_WAIT + Duration::from_secs(3600)] {
            let mut loading = Loading::new(start);
            let stalled = loading.frame(start + elapsed).unwrap();
            assert!(!stalled.animated);
            assert_eq!(stalled.angle, 0.);
            assert_eq!(stalled.scale, 1.);
            assert!(stalled.text.contains("may be stalled"));
            loading.finish(); // Late first frame, failure, cancellation or end.
            assert_eq!(loading.frame(start + elapsed), None);
        }
        let mut loading = Loading::new(start);
        loading.finish();
        loading.finish();
        assert_eq!(loading.frame(start), None);
        assert_eq!(loading.frame(start + MAX_WAIT), None);
        assert!(
            Loading::new(start + MAX_WAIT)
                .frame(start + MAX_WAIT)
                .unwrap()
                .animated
        );
    }
}
