//! Same tiny-skia rasterizer as the Iced software backend. Paths follow
//! assets/evoparseq.svg in its original 128 unit view box.
use crate::stream_loading::Frame;
use tiny_skia::{Color, FillRule, Paint, Path, PathBuilder, Pixmap, Transform};

pub const SIDE: i32 = 160;
pub struct Logo {
    pixels: Pixmap,
    layers: [(Path, Color); 4],
}

fn polygon(points: &[(f32, f32)]) -> Option<Path> {
    let mut p = PathBuilder::new();
    p.move_to(points[0].0, points[0].1);
    for &(x, y) in &points[1..] {
        p.line_to(x, y);
    }
    p.close();
    p.finish()
}

// Opaque top-down Win32 DIB order. Rasterize directly in that order.
fn dib(r: u8, g: u8, b: u8) -> Color {
    Color::from_rgba8(b, g, r, 255)
}

impl Logo {
    pub fn new() -> Option<Self> {
        let mut p = PathBuilder::new();
        // 27-unit rounded corners with cubic quarter arcs.
        let k = 27.0 * 0.552_284_8;
        p.move_to(35., 8.);
        p.line_to(93., 8.);
        p.cubic_to(93. + k, 8., 120., 35. - k, 120., 35.);
        p.line_to(120., 93.);
        p.cubic_to(120., 93. + k, 93. + k, 120., 93., 120.);
        p.line_to(35., 120.);
        p.cubic_to(35. - k, 120., 8., 93. + k, 8., 93.);
        p.line_to(8., 35.);
        p.cubic_to(8., 35. - k, 35. - k, 8., 35., 8.);
        p.close();
        let portal = |x: f32, inner: f32, outer: f32| {
            polygon(&[
                (x, 25.),
                (x, 44.),
                (inner, 53.),
                (inner, 75.),
                (x, 84.),
                (x, 103.),
                (outer, 85.),
                (outer, 43.),
            ])
        };
        Some(Self {
            pixels: Pixmap::new(SIDE as u32, SIDE as u32)?,
            layers: [
                (p.finish()?, dib(16, 36, 61)),
                (portal(57., 42., 26.)?, dib(59, 130, 246)),
                (portal(71., 86., 102.)?, dib(99, 216, 255)),
                (
                    polygon(&[(64., 54.), (74., 64.), (64., 74.), (54., 64.)])?,
                    dib(230, 247, 255),
                ),
            ],
        })
    }
    pub fn render(&mut self, frame: Frame, bg: u32) -> &[u8] {
        let [r, g, b, _] = bg.to_le_bytes();
        self.pixels.fill(dib(r, g, b));
        let [o, x, y] = frame.corners([SIDE as f32 / 2.; 2]);
        let transform = Transform::from_row(
            (x[0] - o[0]) / 128.,
            (x[1] - o[1]) / 128.,
            (y[0] - o[0]) / 128.,
            (y[1] - o[1]) / 128.,
            o[0],
            o[1],
        );
        let mut paint = Paint::default();
        for (path, color) in &self.layers {
            paint.set_color(*color);
            self.pixels
                .fill_path(path, &paint, FillRule::Winding, transform, None);
        }
        self.pixels.data()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raster_uses_theme_and_keeps_centre_and_storage() {
        let mut logo = Logo::new().unwrap();
        let now = std::time::Instant::now();
        let loading = crate::stream_loading::Loading::new(now);
        let frame = loading.frame(now).unwrap();
        let first = logo.render(frame, 0x00332211);
        let ptr = first.as_ptr();
        assert_eq!(&first[..4], &[51, 34, 17, 255]);
        let center = (SIDE * SIDE / 2 + SIDE / 2) as usize * 4;
        assert_eq!(&first[center..center + 4], &[255, 247, 230, 255]);
        let pixels = first.to_vec();
        let rotated = logo.render(
            loading
                .frame(now + std::time::Duration::from_secs(1))
                .unwrap(),
            0x00332211,
        );
        assert_eq!(ptr, rotated.as_ptr());
        assert_ne!(pixels.as_slice(), rotated);
        assert_eq!(&rotated[center..center + 4], &[255, 247, 230, 255]);
    }
}
