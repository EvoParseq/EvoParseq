use crate::desktop::Appearance;
use iced::{
    widget::{button, container},
    Background, Border, Color, Shadow, Theme, Vector,
};
#[derive(Clone, Copy)]
pub struct Palette {
    pub appearance: Appearance,
    pub bg: Color,
    pub surface: Color,
    pub glass: Color,
    pub sidebar: Color,
    pub fg: Color,
    pub muted: Color,
    pub line: Color,
    pub accent: Color,
}
impl Palette {
    pub fn for_theme(theme: &Theme) -> Self {
        Self::new(if matches!(theme, Theme::Light) {
            Appearance::Light
        } else {
            Appearance::Dark
        })
    }
    pub fn input(
        self,
        status: iced::widget::text_input::Status,
    ) -> iced::widget::text_input::Style {
        use iced::widget::text_input::{Status, Style};
        let active = matches!(status, Status::Focused { .. } | Status::Hovered);
        Style {
            background: self.surface.into(),
            border: Border {
                color: if active { self.accent } else { self.line },
                width: 1.,
                radius: 12.into(),
            },
            icon: self.muted,
            placeholder: self.muted,
            value: if matches!(status, Status::Disabled) {
                self.muted
            } else {
                self.fg
            },
            selection: Color {
                a: 0.35,
                ..self.accent
            },
        }
    }
    pub fn pick(self, status: iced::widget::pick_list::Status) -> iced::widget::pick_list::Style {
        use iced::widget::pick_list::{Status, Style};
        Style {
            text_color: self.fg,
            placeholder_color: self.muted,
            handle_color: self.muted,
            background: self.surface.into(),
            border: Border {
                color: if matches!(status, Status::Active) {
                    self.line
                } else {
                    self.accent
                },
                width: 1.,
                radius: 12.into(),
            },
        }
    }
    pub fn menu(self) -> iced::widget::overlay::menu::Style {
        iced::widget::overlay::menu::Style {
            background: self.bg.into(),
            border: Border {
                color: self.line,
                width: 1.,
                radius: 12.into(),
            },
            text_color: self.fg,
            selected_text_color: Color::WHITE,
            selected_background: self.accent.into(),
            shadow: self.card().shadow,
        }
    }

    pub fn new(appearance: Appearance) -> Self {
        match appearance {
            Appearance::Dark => Self {
                appearance,
                bg: Color::from_rgb8(24, 27, 34),
                surface: Color::from_rgba8(47, 54, 69, 0.82),
                glass: Color::from_rgba8(63, 69, 86, 0.78),
                sidebar: Color::from_rgba8(35, 41, 53, 0.90),
                fg: Color::from_rgb8(241, 244, 251),
                muted: Color::from_rgb8(158, 170, 191),
                line: Color::from_rgba8(222, 232, 255, 0.22),
                accent: Color::from_rgb8(104, 139, 255),
            },
            Appearance::Light => Self {
                appearance,
                bg: Color::from_rgb8(243, 245, 249),
                surface: Color::from_rgba8(255, 255, 255, 0.88),
                glass: Color::from_rgba8(243, 247, 255, 0.82),
                sidebar: Color::from_rgba8(229, 234, 244, 0.90),
                fg: Color::from_rgb8(28, 36, 51),
                muted: Color::from_rgb8(105, 119, 140),
                line: Color::from_rgba8(100, 120, 151, 0.32),
                accent: Color::from_rgb8(31, 107, 245),
            },
        }
    }
    pub fn card(self) -> container::Style {
        container::Style {
            text_color: Some(self.fg),
            background: Some(Background::Gradient(
                iced::gradient::Linear::new(iced::Radians(1.45))
                    .add_stop(0., self.surface)
                    .add_stop(
                        1.,
                        Color {
                            r: (self.surface.r - 0.025).max(0.),
                            g: (self.surface.g - 0.025).max(0.),
                            b: (self.surface.b - 0.015).max(0.),
                            ..self.surface
                        },
                    )
                    .into(),
            )),
            border: Border {
                color: self.line,
                width: 1.,
                radius: 18.into(),
            },
            shadow: Shadow {
                color: Color::from_rgba(
                    0.,
                    0.,
                    0.,
                    if self.appearance == Appearance::Dark {
                        0.20
                    } else {
                        0.09
                    },
                ),
                offset: Vector::new(0., 6.),
                blur_radius: 24.,
            },
            ..Default::default()
        }
    }
    pub fn glass(self) -> container::Style {
        let mut style = self.card();
        style.background = Some(Background::Gradient(
            iced::gradient::Linear::new(iced::Radians(1.3))
                .add_stop(0., self.glass)
                .add_stop(
                    1.,
                    Color {
                        a: self.glass.a - 0.08,
                        ..self.glass
                    },
                )
                .into(),
        ));
        // Windows clips the native window. Linux draws these panels inside the stream.
        style.border = if cfg!(target_os = "linux") {
            iced::border::rounded(crate::desktop::OVERLAY_RADIUS)
        } else {
            Border::default()
        };
        style.shadow = Shadow::default();
        style
    }
    pub fn well(self) -> container::Style {
        let mut style = self.card();
        style.border.radius = 11.into();
        style.shadow = Shadow::default();
        style
    }
    pub fn neutral_button(self) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |theme, status| {
            let mut style = self.button(false, false)(theme, status);
            style.background = self.card().background;
            style.border = Border {
                color: self.line,
                width: 1.,
                radius: 11.into(),
            };
            style.shadow = Shadow {
                color: Color::from_rgba(0., 0., 0., 0.07),
                offset: Vector::new(0., 2.),
                blur_radius: 5.,
            };
            style
        }
    }
    pub fn scroll(
        self,
        theme: &Theme,
        status: iced::widget::scrollable::Status,
    ) -> iced::widget::scrollable::Style {
        let mut s = iced::widget::scrollable::default(theme, status);
        for rail in [&mut s.vertical_rail, &mut s.horizontal_rail] {
            rail.background = Some(
                Color {
                    a: 0.08,
                    ..self.muted
                }
                .into(),
            );
            rail.border = Border {
                radius: 8.into(),
                ..Default::default()
            };
            rail.scroller.background = Color {
                a: 0.55,
                ..self.muted
            }
            .into();
            rail.scroller.border = Border {
                radius: 8.into(),
                ..Default::default()
            };
        }
        s
    }
    pub fn sidebar(self) -> container::Style {
        container::Style {
            background: Some(Background::Gradient(
                iced::gradient::Linear::new(iced::Radians(1.4))
                    .add_stop(0., self.sidebar)
                    .add_stop(
                        1.,
                        Color {
                            a: 0.72,
                            ..self.sidebar
                        },
                    )
                    .into(),
            )),
            text_color: Some(self.fg),
            ..Default::default()
        }
    }
    pub fn button(
        self,
        primary: bool,
        selected: bool,
    ) -> impl Fn(&Theme, button::Status) -> button::Style {
        move |_, status| {
            let disabled = matches!(status, button::Status::Disabled);
            let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
            let background = if disabled {
                self.surface
            } else if primary {
                self.accent
            } else if selected {
                self.glass
            } else if hover {
                self.surface
            } else {
                Color::TRANSPARENT
            };
            button::Style {
                background: Some(if primary && !disabled {
                    Background::Gradient(
                        iced::gradient::Linear::new(iced::Radians(1.57))
                            .add_stop(
                                0.,
                                Color {
                                    r: (self.accent.r + 0.08).min(1.),
                                    g: (self.accent.g + 0.08).min(1.),
                                    b: self.accent.b,
                                    a: 1.,
                                },
                            )
                            .add_stop(
                                1.,
                                Color {
                                    r: (self.accent.r - 0.04).max(0.),
                                    g: (self.accent.g - 0.04).max(0.),
                                    b: (self.accent.b - 0.03).max(0.),
                                    a: 1.,
                                },
                            )
                            .into(),
                    )
                } else {
                    background.into()
                }),
                text_color: if disabled {
                    self.muted
                } else if primary {
                    Color::WHITE
                } else {
                    self.fg
                },
                border: Border {
                    color: if primary && !disabled {
                        self.accent
                    } else {
                        self.line
                    },
                    width: if primary || hover || selected { 1. } else { 0. },
                    radius: 12.into(),
                },
                ..Default::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overlay_surface_has_no_second_outline_or_shadow_in_either_theme() {
        for appearance in [Appearance::Light, Appearance::Dark] {
            let palette = Palette::new(appearance);
            let glass = palette.glass();
            assert_eq!(glass.border.width, 0.);
            assert_eq!(
                glass.border.radius,
                if cfg!(target_os = "linux") {
                    crate::desktop::OVERLAY_RADIUS.into()
                } else {
                    0.into()
                }
            );
            assert_eq!(glass.shadow, Shadow::default());
            assert!(glass.background.is_some());
            assert_eq!(palette.well().border.width, 1.);
        }
    }
}
