//! Same tiny-skia rasterizer as the Iced software backend. Paths follow
//! assets/evoparseq.svg in its original 128 unit view box.
use crate::stream_loading::Frame;
use tiny_skia::{Color, FillRule, Paint, Path, PathBuilder, Pixmap, Transform};

pub const SIDE: i32 = 160;
pub struct Logo {
    pixels: Pixmap,
    layers: [(Path, Color); 4],
}

fn layer(art: &crate::stream_loading::Layer) -> Option<(Path, Color)> {
    use crate::stream_loading::Segment;
    let mut path = PathBuilder::new();
    path.move_to(art.start.0, art.start.1);
    for segment in art.segments {
        match *segment {
            Segment::Line((x, y)) => path.line_to(x, y),
            Segment::Curve((x, y), (a, b), (c, d)) => path.cubic_to(x, y, a, b, c, d),
        }
    }
    path.close();
    let [r, g, b] = art.rgb;
    Some((path.finish()?, dib(r, g, b)))
}

// Opaque top-down Win32 DIB order. Rasterize directly in that order.
fn dib(r: u8, g: u8, b: u8) -> Color {
    Color::from_rgba8(b, g, r, 255)
}

impl Logo {
    pub fn new() -> Option<Self> {
        let [a, b, c, d] = &crate::stream_loading::ART;
        Some(Self {
            pixels: Pixmap::new(SIDE as u32, SIDE as u32)?,
            layers: [layer(a)?, layer(b)?, layer(c)?, layer(d)?],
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
