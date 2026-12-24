//! Small vector icons drawn by Iced, independent of OS icon fonts.
use iced::{
    mouse,
    widget::canvas::{self, Canvas, Frame, Geometry, LineCap, Path, Stroke},
    Color, Point, Rectangle, Renderer, Theme,
};
#[derive(Clone, Copy)]
pub enum Kind {
    Computer,
    Settings,
    Stats,
    Identity,
    Fullscreen,
    Copy,
    Sun,
    Moon,
    Hide,
}
pub struct Icon {
    kind: Kind,
    color: Color,
}
fn segments(kind: Kind) -> Vec<([f32; 2], [f32; 2])> {
    match kind {
        Kind::Sun => (0..8)
            .map(|i| {
                let a = i as f32 * std::f32::consts::TAU / 8.;
                (
                    [12. + 8. * a.cos(), 12. + 8. * a.sin()],
                    [12. + 10. * a.cos(), 12. + 10. * a.sin()],
                )
            })
            .collect(),
        Kind::Moon => vec![
            ([15., 3.], [19., 6.]),
            ([19., 6.], [21., 11.]),
            ([21., 11.], [19., 17.]),
            ([19., 17.], [14., 21.]),
            ([14., 21.], [8., 20.]),
            ([8., 20.], [4., 16.]),
            ([4., 16.], [3., 10.]),
            ([3., 10.], [6., 5.]),
            ([6., 5.], [6., 10.]),
            ([6., 10.], [9., 14.]),
            ([9., 14.], [14., 14.]),
            ([14., 14.], [17., 10.]),
            ([17., 10.], [15., 3.]),
        ],
        Kind::Hide => vec![
            ([3., 9.], [8., 14.]),
            ([8., 14.], [16., 14.]),
            ([16., 14.], [21., 9.]),
            ([5., 12.], [3., 16.]),
            ([12., 14.], [12., 19.]),
            ([19., 12.], [21., 16.]),
        ],
        Kind::Computer => vec![
            ([3., 4.], [21., 4.]),
            ([21., 4.], [21., 16.]),
            ([21., 16.], [3., 16.]),
            ([3., 16.], [3., 4.]),
            ([12., 16.], [12., 21.]),
            ([7., 21.], [17., 21.]),
        ],
        Kind::Settings => (0..8)
            .map(|i| {
                let angle = i as f32 * std::f32::consts::TAU / 8.;
                (
                    [12. + 8. * angle.cos(), 12. + 8. * angle.sin()],
                    [12. + 10. * angle.cos(), 12. + 10. * angle.sin()],
                )
            })
            .collect(),
        Kind::Stats => vec![
            ([4., 19.], [4., 13.]),
            ([9., 19.], [9., 5.]),
            ([14., 19.], [14., 10.]),
            ([19., 19.], [19., 2.]),
        ],
        Kind::Identity => vec![
            ([10., 14.], [20., 4.]),
            ([17., 7.], [20., 10.]),
            ([19., 5.], [22., 8.]),
        ],
        Kind::Copy => vec![
            ([4., 7.], [17., 7.]),
            ([17., 7.], [17., 21.]),
            ([17., 21.], [4., 21.]),
            ([4., 21.], [4., 7.]),
            ([8., 3.], [21., 3.]),
            ([21., 3.], [21., 17.]),
        ],
        Kind::Fullscreen => vec![
            ([3., 9.], [3., 3.]),
            ([3., 3.], [9., 3.]),
            ([15., 3.], [21., 3.]),
            ([21., 3.], [21., 9.]),
            ([21., 15.], [21., 21.]),
            ([21., 21.], [15., 21.]),
            ([9., 21.], [3., 21.]),
            ([3., 21.], [3., 15.]),
        ],
    }
}
pub fn icon<'a, M: 'a>(kind: Kind, color: Color) -> iced::Element<'a, M> {
    sized_icon(kind, color, 24.)
}
pub fn compact_icon<'a, M: 'a>(kind: Kind, color: Color) -> iced::Element<'a, M> {
    sized_icon(kind, color, 16.)
}
fn sized_icon<'a, M: 'a>(kind: Kind, color: Color, size: f32) -> iced::Element<'a, M> {
    Canvas::new(Icon { kind, color })
        .width(size)
        .height(size)
        .into()
}
impl<M> canvas::Program<M> for Icon {
    type State = ();
    fn draw(
        &self,
        _: &(),
        renderer: &Renderer,
        _: &Theme,
        bounds: Rectangle,
        _: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        frame.scale((bounds.width / 24.).min(bounds.height / 24.));
        let stroke = Stroke::default()
            .with_color(self.color)
            .with_width(1.6)
            .with_line_cap(LineCap::Round);
        for (a, b) in if matches!(self.kind, Kind::Moon) {
            Vec::new()
        } else {
            segments(self.kind)
        } {
            frame.stroke(
                &Path::line(Point::new(a[0], a[1]), Point::new(b[0], b[1])),
                stroke,
            );
        }
        match self.kind {
            Kind::Moon => {
                let path = Path::new(|b| {
                    b.move_to(Point::new(16., 3.));
                    b.bezier_curve_to(
                        Point::new(5., 0.),
                        Point::new(-1., 12.),
                        Point::new(6., 19.),
                    );
                    b.bezier_curve_to(
                        Point::new(12., 25.),
                        Point::new(23., 20.),
                        Point::new(21., 11.),
                    );
                    b.bezier_curve_to(
                        Point::new(15., 18.),
                        Point::new(5., 8.),
                        Point::new(16., 3.),
                    );
                    b.close();
                });
                frame.stroke(&path, stroke);
            }
            Kind::Sun => frame.stroke(&Path::circle(Point::new(12., 12.), 4.5), stroke),
            Kind::Settings => {
                frame.stroke(&Path::circle(Point::new(12., 12.), 6.5), stroke);
                frame.stroke(&Path::circle(Point::new(12., 12.), 2.5), stroke);
            }
            Kind::Identity => frame.stroke(&Path::circle(Point::new(7., 17.), 5.), stroke),
            _ => {}
        }
        vec![frame.into_geometry()]
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vector_icons_fit_their_shared_control_bounds() {
        for kind in [
            Kind::Computer,
            Kind::Settings,
            Kind::Stats,
            Kind::Identity,
            Kind::Fullscreen,
            Kind::Copy,
            Kind::Sun,
            Kind::Moon,
            Kind::Hide,
        ] {
            let paths = segments(kind);
            assert!(!paths.is_empty());
            for (a, b) in paths {
                for n in a.into_iter().chain(b) {
                    assert!(n.is_finite() && (0.0..=24.).contains(&n));
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) struct Startup(pub crate::stream_loading::Frame);

#[cfg(target_os = "linux")]
impl<M> canvas::Program<M> for Startup {
    type State = ();
    fn draw(
        &self,
        _: &(),
        renderer: &Renderer,
        _: &Theme,
        bounds: Rectangle,
        _: mouse::Cursor,
    ) -> Vec<Geometry> {
        use crate::stream_loading::{Segment, ART};
        let mut frame = Frame::new(renderer, bounds.size());
        let [o, x, y] = self.0.corners([bounds.width / 2., bounds.height / 2.]);
        let point = |(u, v): (f32, f32)| {
            Point::new(
                o[0] + ((x[0] - o[0]) * u + (y[0] - o[0]) * v) / 128.,
                o[1] + ((x[1] - o[1]) * u + (y[1] - o[1]) * v) / 128.,
            )
        };
        for layer in &ART {
            let path = Path::new(|p| {
                p.move_to(point(layer.start));
                for segment in layer.segments {
                    match *segment {
                        Segment::Line(a) => p.line_to(point(a)),
                        Segment::Curve(a, b, c) => p.bezier_curve_to(point(a), point(b), point(c)),
                    }
                }
                p.close();
            });
            let [r, g, b] = layer.rgb;
            frame.fill(&path, Color::from_rgb8(r, g, b));
        }
        vec![frame.into_geometry()]
    }
}

pub struct Qr<'a>(pub &'a evoparseq_core::pairing_qr::PairingQr);
impl<M> canvas::Program<M> for Qr<'_> {
    type State = ();
    fn draw(
        &self,
        _: &(),
        renderer: &Renderer,
        _: &Theme,
        bounds: Rectangle,
        _: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let unit = (bounds.width.min(bounds.height) / self.0.side as f32)
            .floor()
            .max(1.0);
        frame.fill_rectangle(Point::ORIGIN, bounds.size(), Color::WHITE);
        for &(x, y, w) in &self.0.runs {
            frame.fill_rectangle(
                Point::new(x as f32 * unit, y as f32 * unit),
                iced::Size::new(w as f32 * unit, unit),
                Color::BLACK,
            );
        }
        vec![frame.into_geometry()]
    }
}
