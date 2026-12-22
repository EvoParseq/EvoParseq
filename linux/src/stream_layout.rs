//! Logical coordinates shared by Iced and the Wayland input adapter.
use crate::desktop;
use iced::{Point, Rectangle, Size, Vector};

pub const EDGE: f32 = 5.;
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub size: Size,
    pub scale: f32,
    pub fullscreen: bool,
    pub bar: Option<Rectangle>,
    pub flyout: Option<Rectangle>,
    pub drag: Option<Point>,
    offset: Vector,
}
impl Default for Layout {
    fn default() -> Self {
        Self {
            scale: 1.,
            size: Size::new(1280., 720. + desktop::CAPTION_HEIGHT),
            fullscreen: false,
            bar: None,
            flyout: None,
            drag: None,
            offset: Vector::ZERO,
        }
    }
}
impl Layout {
    pub fn caption(self) -> f32 {
        if self.fullscreen {
            0.
        } else {
            desktop::CAPTION_HEIGHT
        }
    }
    pub fn video_size(self) -> (u32, u32) {
        (
            self.size.width.max(1.).round() as u32,
            (self.size.height - self.caption()).max(1.).round() as u32,
        )
    }
    pub fn buffer_size(self) -> (u32, u32) {
        let scale = self.scale;
        let (w, h) = self.video_size();
        (
            (w as f32 * scale).round().max(1.) as u32,
            (h as f32 * scale).round().max(1.) as u32,
        )
    }
    pub fn local(self, p: Point) -> bool {
        let edge = if self.fullscreen { 0. } else { EDGE };
        self.drag.is_some()
            || p.y < self.caption()
            || p.x < edge
            || p.x >= self.size.width - edge
            || p.y >= self.size.height - edge
            || [self.bar, self.flyout]
                .into_iter()
                .flatten()
                .any(|r| r.contains(p))
    }
    pub fn move_to(&mut self, pos: Point) {
        if let Some(last) = self.drag.replace(pos) {
            self.offset = self.offset + (pos - last);
        }
    }
    pub fn arrange(&mut self, hidden: bool, compact: bool, expanded: bool) {
        self.flyout = None;
        if hidden {
            self.drag = None;
            self.bar = None;
            return;
        }
        let (w, h) = desktop::overlay_dimensions(false, compact);
        let (fw, fh) = desktop::overlay_size(true);
        let panel = expanded && !compact;
        let extent = h + if panel { 8. + fh } else { 0. };
        let (width, height) = self.video_size();
        let base = ((width as i32 - w as i32) / 2, self.caption() as i32 + 18);
        let (x, y) = desktop::overlay_position(
            (0, self.caption() as i32, width as i32, height as i32),
            (w as i32, extent as i32),
            (
                base.0 + self.offset.x.round() as i32,
                base.1 + self.offset.y.round() as i32,
            ),
        );
        if self.drag.is_some() {
            self.offset = Vector::new((x - base.0) as f32, (y - base.1) as f32);
        }
        let (x, y) = (x as f32, y as f32);
        self.bar = Some(Rectangle {
            x,
            y,
            width: w,
            height: h,
        });
        if panel {
            self.flyout = Some(Rectangle {
                x: x + w - fw,
                y: y + h + 8.,
                width: fw,
                height: fh,
            });
        }
    }
}
