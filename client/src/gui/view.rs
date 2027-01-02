use super::{
    app::{App, Message},
    icons::{compact_icon, icon, Kind},
    style::Palette,
};
use crate::desktop::{self, Appearance, Page};
use iced::{
    widget::{
        button, column, container, mouse_area, pick_list, row, rule, scrollable, text, text_input,
        toggler, Space,
    },
    Alignment, Element, Font, Length,
};
fn title(value: impl Into<String>, size: impl Into<iced::Pixels>) -> iced::widget::Text<'static> {
    text(value.into()).size(size).font(Font {
        weight: iced::font::Weight::Semibold,
        ..Font::with_name(crate::desktop::FONT_FAMILY)
    })
}
fn action<'a>(
    label: impl Into<String>,
    event: Option<Message>,
    p: Palette,
    primary: bool,
) -> Element<'a, Message> {
    let mut b = button(text(label.into()).size(14))
        .padding([11, 18])
        .style(p.button(primary, false));
    if let Some(event) = event {
        b = b.on_press(event)
    }
    b.into()
}
fn field<'a>(
    label: &'static str,
    value: &'a str,
    placeholder: &'a str,
    send: fn(String) -> Message,
    enabled: bool,
) -> Element<'a, Message> {
    column![
        text(label).size(13),
        text_input(placeholder, value)
            .padding(12)
            .size(15)
            .on_input_maybe(enabled.then_some(send))
            .style(|theme, status| Palette::for_theme(theme).input(status))
    ]
    .spacing(8)
    .into()
}
fn choice<'a, T: Clone + Eq + std::fmt::Display + 'a>(
    label: &'static str,
    options: Vec<T>,
    selected: T,
    send: impl Fn(T) -> Message + 'a,
    enabled: bool,
    p: Palette,
) -> Element<'a, Message> {
    let control: Element<'a, Message> = if enabled {
        pick_list(options, Some(selected), send)
            .padding(12)
            .width(Length::Fill)
            .style(|theme, status| Palette::for_theme(theme).pick(status))
            .menu_style(|theme| Palette::for_theme(theme).menu())
            .into()
    } else {
        container(text(selected.to_string()).size(15).color(p.muted))
            .padding(12)
            .width(Length::Fill)
            .style(move |_| p.well())
            .into()
    };
    column![text(label).size(13), control]
        .spacing(8)
        .width(Length::Fill)
        .into()
}
fn video_settings<'a>(
    draft: &desktop::VideoDraft,
    rows: u32,
    displays: (usize, fn(usize) -> Message),
    size_event: fn(usize, String) -> Message,
    events: [fn(String) -> Message; 3],
    enabled: bool,
    p: Palette,
) -> Element<'a, Message> {
    let (count, select) = displays;
    let index = draft.selected_display.min(count - 1);
    let (options, resolution) = draft.resolution_options(index);
    let mut sizes = row![].spacing(10);
    if count > 1 {
        sizes = sizes.push(
            column![
                text("Display").size(13),
                pick_list((1..=count).collect::<Vec<_>>(), Some(index + 1), move |n| {
                    select(n - 1)
                })
                .padding(12)
                .width(83)
                .style(|theme, status| Palette::for_theme(theme).pick(status))
                .menu_style(|theme| Palette::for_theme(theme).menu())
            ]
            .spacing(8),
        );
    }
    let sizes = sizes.push(choice(
        "Resolution",
        options,
        resolution,
        move |size| size_event(index, size),
        enabled,
        p,
    ));
    let limit = draft.video().map_or(0, |v| v.height.div_ceil(16));
    let choices = [0, 1, 2, 4, 8, 16, 32]
        .into_iter()
        .filter(|v| *v <= limit)
        .map(|v| v.to_string())
        .collect();
    column![
        sizes,
        row![
            choice(
                "FPS",
                desktop::choices(&desktop::FRAME_RATES, &draft.fps),
                draft.fps.clone(),
                events[0],
                enabled,
                p
            ),
            choice(
                draft.bitrate_label(),
                desktop::choices(&desktop::BITRATES, &draft.bitrate),
                draft.bitrate.clone(),
                events[1],
                enabled,
                p
            )
        ]
        .spacing(12),
    ]
    .extend(
        (draft.codec == evoparseq_core::config::VideoCodec::H264).then(|| {
            choice(
                "H.264 slice rows · 0 = encoder default",
                choices,
                rows.to_string(),
                events[2],
                enabled,
                p,
            )
        }),
    )
    .spacing(14)
    .into()
}
fn subtitle<'a>(value: impl Into<String>, p: Palette) -> iced::widget::Text<'a> {
    text(value.into()).size(13).color(p.muted)
}
fn card<'a>(content: impl Into<Element<'a, Message>>, p: Palette) -> Element<'a, Message> {
    container(content)
        .padding(22)
        .style(move |_| p.card())
        .into()
}
fn status(app: &App) -> &'static str {
    match &app.active {
        Some(s) if s.window.ready() => "Streaming",
        Some(_) => "Connecting…",
        None if app.busy() => "Connecting…",
        None => "Saved computer",
    }
}
fn window_buttons(id: iced::window::Id) -> Element<'static, Message> {
    row![
        button(text("●").size(21).color(iced::Color::from_rgb8(
            desktop::WINDOW_BUTTON_COLORS[0][0],
            desktop::WINDOW_BUTTON_COLORS[0][1],
            desktop::WINDOW_BUTTON_COLORS[0][2]
        )))
        .padding(2)
        .style(button::text)
        .on_press(Message::Close(id)),
        button(text("●").size(21).color(iced::Color::from_rgb8(
            desktop::WINDOW_BUTTON_COLORS[1][0],
            desktop::WINDOW_BUTTON_COLORS[1][1],
            desktop::WINDOW_BUTTON_COLORS[1][2]
        )))
        .padding(2)
        .style(button::text)
        .on_press(Message::Minimize(id)),
        button(text("●").size(21).color(iced::Color::from_rgb8(
            desktop::WINDOW_BUTTON_COLORS[2][0],
            desktop::WINDOW_BUTTON_COLORS[2][1],
            desktop::WINDOW_BUTTON_COLORS[2][2]
        )))
        .padding(2)
        .style(button::text)
        .on_press(Message::Maximize(id))
    ]
    .spacing(7)
    .into()
}
#[cfg(target_os = "linux")]
fn resize_edges<'a>(id: iced::window::Id, body: Element<'a, Message>) -> Element<'a, Message> {
    use crate::stream_layout::EDGE;
    use iced::{mouse::Interaction::*, widget::stack, window::Direction::*};
    let edge = |dir, width: Length, height: Length, cursor| {
        mouse_area(Space::new().width(width).height(height))
            .interaction(cursor)
            .on_press(Message::Resize(id, dir))
    };
    let px = Length::Fixed(EDGE);
    let fill = Length::Fill;
    stack![
        body,
        column![
            row![
                edge(NorthWest, px, px, ResizingDiagonallyDown),
                edge(North, fill, px, ResizingVertically),
                edge(NorthEast, px, px, ResizingDiagonallyUp)
            ],
            row![
                edge(West, px, fill, ResizingHorizontally),
                Space::new().width(fill),
                edge(East, px, fill, ResizingHorizontally)
            ]
            .height(fill),
            row![
                edge(SouthWest, px, px, ResizingDiagonallyUp),
                edge(South, fill, px, ResizingVertically),
                edge(SouthEast, px, px, ResizingDiagonallyDown)
            ]
        ]
    ]
    .into()
}
#[cfg(target_os = "linux")]
fn stream<'a>(app: &'a App, p: Palette, id: iced::window::Id) -> Element<'a, Message> {
    let secondary = app.secondary(id);
    let layout = secondary.map_or(app.layout, |w| *w.layout.lock().unwrap());
    let mut base = column![].width(Length::Fill).height(Length::Fill);
    if !layout.fullscreen {
        let drag = mouse_area(
            container(title("EvoParseq", 16))
                .width(Length::Fill)
                .center_y(desktop::CAPTION_HEIGHT),
        )
        .on_press(Message::MoveWindow(id))
        .on_double_click(Message::Maximize(id));
        base = base.push(
            container(
                row![window_buttons(id), drag]
                    .spacing(18)
                    .padding([0, 18])
                    .align_y(Alignment::Center),
            )
            .style(move |_| container::Style {
                background: Some(p.bg.into()),
                text_color: Some(p.fg),
                border: iced::border::rounded(iced::border::top(desktop::WINDOW_RADIUS)),
                ..Default::default()
            }),
        );
    }
    if let Some(frame) = app
        .active
        .as_ref()
        .map(|s| secondary.unwrap_or(&s.window))
        .filter(|w| !w.ready())
        .and_then(|w| w.loading.frame(std::time::Instant::now()))
    {
        use crate::stream_loading::{FONT_SIZE, TEXT_OFFSET};
        let tile = iced::widget::canvas(super::icons::Startup(frame))
            .width(160)
            .height(160);
        let label = container(
            text(frame.text)
                .size(FONT_SIZE)
                .color(p.fg)
                .align_x(iced::alignment::Horizontal::Center),
        )
        .center_x(Length::Fill)
        .padding(iced::Padding {
            top: ((layout.size.height - layout.caption()) * 0.5 + TEXT_OFFSET).max(0.),
            ..Default::default()
        });
        base = base.push(
            container(iced::widget::stack![
                container(tile).center(Length::Fill),
                label
            ])
            .width(Length::Fill)
            .height(Length::Fill)
            .clip(true)
            .style(move |_| container::Style {
                background: Some(p.bg.into()),
                ..Default::default()
            }),
        );
    }
    let mut content = iced::widget::stack![base];
    let place = |rect: iced::Rectangle, view: Element<'a, Message>| {
        container(
            container(view)
                .width(rect.width)
                .height(rect.height)
                .clip(true),
        )
        .padding(iced::Padding {
            top: rect.y,
            left: rect.x,
            ..Default::default()
        })
    };
    if let Some(rect) = layout.bar {
        content = content.push(place(rect, overlay(app, p)));
    }
    if let Some(rect) = layout.flyout {
        content = content.push(place(rect, flyout(app, p)));
    }
    if layout.fullscreen {
        content.into()
    } else {
        resize_edges(id, content.into())
    }
}
pub fn view(app: &App, id: iced::window::Id) -> Element<'_, Message> {
    let p = Palette::new(app.book.appearance);
    #[cfg(target_os = "linux")]
    if app.secondary(id).is_some() {
        return stream(app, p, id);
    }
    if app.overlay == Some(id) {
        #[cfg(target_os = "linux")]
        return stream(app, p, id);
        #[cfg(windows)]
        return overlay(app, p);
    }
    if app.flyout == Some(id) {
        return flyout(app, p);
    }
    let dots = window_buttons(app.main);
    let drag = mouse_area(
        container(
            row![
                title("EvoParseq", 16),
                Space::new().width(10),
                subtitle("Remote Desktop Client", p),
                Space::new().width(Length::Fill)
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .center_y(desktop::CAPTION_HEIGHT)
        .padding([0, 18]),
    );
    #[cfg(target_os = "linux")]
    let drag = drag
        .on_press(Message::Drag(app.main))
        .on_double_click(Message::Maximize(app.main));
    let caption = row![
        dots,
        drag,
        button(icon(
            if app.book.appearance == Appearance::Dark {
                Kind::Sun
            } else {
                Kind::Moon
            },
            p.fg
        ))
        .padding(2)
        .style(p.neutral_button())
        .on_press(Message::Appearance(
            if app.book.appearance == Appearance::Dark {
                Appearance::Light
            } else {
                Appearance::Dark
            }
        ))
    ]
    .align_y(Alignment::Center)
    .padding([0, 18])
    .height(desktop::CAPTION_HEIGHT)
    .spacing(18);
    let mut nav = column![Space::new().height(2)].spacing(8);
    for (page, label) in desktop::NAVIGATION {
        let kind = match page {
            Page::Hosts => Kind::Computer,
            Page::Settings => Kind::Settings,
            _ => Kind::Identity,
        };
        nav = nav.push(
            button(
                row![icon(kind, p.muted), text(label).size(15)]
                    .spacing(12)
                    .align_y(Alignment::Center),
            )
            .padding([13, 15])
            .width(Length::Fill)
            .style(p.button(
                false,
                app.edit.page == page
                    || (page == Page::Hosts && matches!(app.edit.page, Page::Add | Page::Details)),
            ))
            .on_press(Message::Navigate(page)),
        );
    }
    let identity_card = container(
        column![
            button(text(crate::model::OWN_LABEL).size(12).color(p.muted))
                .padding(0)
                .style(button::text)
                .on_press(Message::Navigate(Page::Identity)),
            row![
                container(text(desktop::compact_key(&app.public)).size(12))
                    .padding([9, 10])
                    .width(Length::Fill)
                    .style(move |_| {
                        let mut s = p.card();
                        s.border.radius = 10.into();
                        s.shadow = Default::default();
                        s
                    }),
                button(text("Copy").size(12))
                    .padding([9, 10])
                    .style(p.neutral_button())
                    .on_press(Message::CopyKey)
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            button(
                text(if app.pairing_qr.is_some() {
                    "Hide QR code"
                } else {
                    evoparseq_core::pairing_qr::SHOW
                })
                .size(13)
            )
            .style(p.neutral_button())
            .on_press(Message::ToggleQr)
        ]
        .spacing(12),
    )
    .padding(16)
    .width(Length::Fill)
    .style(move |_| p.card());
    let side = container(
        nav.push(Space::new().height(24))
            .push(rule::horizontal(1))
            .push(Space::new().height(18))
            .push(identity_card),
    )
    .padding(22)
    .width(desktop::SIDEBAR)
    .height(Length::Fill)
    .style(move |_| {
        let mut s = p.sidebar();
        if cfg!(target_os = "linux") {
            s.border.radius = iced::border::bottom_left(desktop::WINDOW_RADIUS);
        }
        s
    });
    let content = match app.edit.page {
        Page::Hosts => hosts(app, p),
        Page::Add => add_host(app, p),
        Page::Identity => identity(app, p),
        Page::Details => host_details(app, p),
        Page::Settings => settings(app, p),
    };
    let mut body = column![content].spacing(18).width(Length::Fill);
    if let Some(session) = &app.active {
        body = body.push(action(
            if session
                .window
                .overlay_collapsed
                .load(std::sync::atomic::Ordering::Acquire)
            {
                "Show session controls · Ctrl+Shift+O"
            } else {
                "Hide session controls · Ctrl+Shift+O"
            },
            Some(Message::ToggleOverlay),
            p,
            false,
        ));
    }
    if let Some(error) = &app.edit.error {
        body = body.push(
            container(
                column![
                    text("Attention required").size(16).color(p.fg),
                    text(error).size(14).color(p.muted),
                ]
                .spacing(6),
            )
            .width(Length::Fill)
            .padding([16, 20])
            .style(move |_| p.card()),
        );
    }
    let main = row![
        side,
        container(
            scrollable(container(body).padding(iced::Padding {
                right: desktop::SCROLL_GUTTER,
                bottom: 8.,
                ..Default::default()
            }))
            .style(|theme, status| Palette::for_theme(theme).scroll(theme, status))
            .direction(scrollable::Direction::Vertical(
                scrollable::Scrollbar::new().width(6).scroller_width(6)
            ))
            .height(Length::Fill)
        )
        .padding(26)
        .width(Length::Fill)
        .style(move |_| container::Style {
            border: if cfg!(target_os = "linux") {
                iced::border::rounded(iced::border::bottom_right(desktop::WINDOW_RADIUS))
            } else {
                Default::default()
            },
            background: Some(iced::Color { a: 0.94, ..p.bg }.into()),
            text_color: Some(p.fg),
            ..Default::default()
        })
    ];
    let main: Element<'_, Message> = if let Some(notice) = app.updates.notice() {
        use evoparseq_core::updates;
        let dialog = container(card(
            column![
                title("Update available", 22),
                text(notice).size(16),
                subtitle(updates::MANUAL, p),
                row![
                    action("Later", Some(Message::DismissUpdate), p, false),
                    action(
                        updates::CHANGELOG,
                        Some(Message::OpenUpdate(false)),
                        p,
                        false
                    ),
                    action(updates::DOWNLOAD, Some(Message::OpenUpdate(true)), p, true)
                ]
                .spacing(8)
            ]
            .spacing(18),
            p,
        ))
        .max_width(530);
        iced::widget::stack![
            main,
            iced::widget::opaque(container(dialog).center(Length::Fill).style(|_| {
                container::Style {
                    background: Some(iced::Color::from_rgba(0., 0., 0., 0.46).into()),
                    ..Default::default()
                }
            }))
        ]
        .into()
    } else {
        main.into()
    };
    let body: Element<'_, Message> = container(
        column![
            container(caption).style(move |_| {
                let mut s = p.glass();
                s.border.radius = if cfg!(target_os = "linux") {
                    iced::border::top(desktop::WINDOW_RADIUS)
                } else {
                    0.into()
                };
                s.border.width = 0.;
                s.shadow = Default::default();
                s
            }),
            main
        ]
        .height(Length::Fill),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .style(move |_| {
        let mut s = p.card();
        s.background = Some(p.bg.into());
        s.border.radius = if cfg!(target_os = "linux") {
            s.shadow = Default::default();
            desktop::WINDOW_RADIUS.into()
        } else {
            0.into()
        };
        s.border.width = 0.;
        s
    })
    .into();
    #[cfg(target_os = "linux")]
    let body = resize_edges(id, body);
    body
}
fn host_menu(index: usize, p: Palette) -> Element<'static, Message> {
    button(text("•••").size(14))
        .padding([8, 12])
        .style(p.neutral_button())
        .on_press(Message::Manage(index))
        .into()
}
fn host_details(app: &App, p: Palette) -> Element<'_, Message> {
    let Some(host) = app.edit.selected.and_then(|i| app.book.hosts.get(i)) else {
        return text("Select a saved computer").into();
    };
    let (gpu_choices, gpu) = desktop::encoder_choices(host);
    column![
        title("Computer details", desktop::HEADING),
        subtitle(host.name.clone(), p),
        card(
            column![
                subtitle(crate::model::HOST_LABEL, p),
                text(desktop::short_key(&host.public_key)).size(15),
                subtitle("Encoder GPU · applies on next connection", p),
                choice("Host GPU", gpu_choices, gpu, Message::Encoder, true, p),
                text("Physical display: choose the GPU connected to that monitor. Virtual display: the selected GPU renders and encodes the session display.")
                    .size(13).color(p.muted),
                row![
                    action("Back", Some(Message::Navigate(Page::Hosts)), p, false),
                    button(row![icon(Kind::Copy, p.fg), text("Copy key")].spacing(8))
                        .padding([10, 14])
                        .style(p.neutral_button())
                        .on_press(Message::CopyHost),
                    Space::new().width(Length::Fill),
                    action(
                        "Remove computer",
                        (!app.busy()).then_some(Message::Remove),
                        p,
                        false
                    )
                ]
            ]
            .spacing(22),
            p
        )
    ]
    .spacing(24)
    .into()
}
fn hosts(app: &App, p: Palette) -> Element<'_, Message> {
    let header = row![
        column![
            title("Your computers", desktop::HEADING),
            subtitle("Saved remote hosts", p)
        ]
        .spacing(7),
        Space::new().width(Length::Fill),
        button(text("+  Add host").size(14))
            .padding([10, 16])
            .style(p.neutral_button())
            .on_press(Message::Navigate(Page::Add))
    ]
    .align_y(Alignment::Center);
    let mut list = column![].spacing(14);
    for (index, host) in app.book.hosts.iter().enumerate() {
        let color = if index % 2 == 0 {
            p.accent
        } else {
            iced::Color::from_rgb8(123, 105, 203)
        };
        let glyph = container(icon(Kind::Computer, color))
            .center_x(56)
            .center_y(56)
            .style(move |_| {
                let mut s = p.well();
                s.background = Some(iced::Color { a: 0.14, ..color }.into());
                s
            });
        let name = column![
            title(host.name.clone(), 20),
            subtitle(
                if app.is_active_host(&host.public_key) {
                    status(app)
                } else {
                    app.presence
                        .iter()
                        .find(|entry| entry.key == host.public_key)
                        .map_or("Unknown", |entry| entry.status.label())
                },
                p
            )
        ]
        .spacing(7);
        let presence = app
            .presence
            .iter()
            .find(|entry| entry.key == host.public_key);
        let state = presence.map_or(evoparseq_core::presence::Status::Unknown, |entry| {
            entry.status
        });
        let color = match state {
            evoparseq_core::presence::Status::Online => iced::Color::from_rgb8(52, 199, 89),
            evoparseq_core::presence::Status::Busy => iced::Color::from_rgb8(255, 159, 10),
            evoparseq_core::presence::Status::Offline => iced::Color::from_rgb8(255, 69, 58),
            evoparseq_core::presence::Status::Unknown => p.muted,
        };
        let name = column![
            name,
            row![text("●").size(10).color(color), subtitle(state.detail(), p)]
                .spacing(6)
                .align_y(Alignment::Center)
        ]
        .spacing(5);
        let select = button(row![glyph, name].spacing(16).align_y(Alignment::Center))
            .padding(0)
            .width(Length::Fill)
            .style(p.button(false, false))
            .on_press(Message::Select(index));
        let connect = action(
            "Connect",
            (!app.busy()).then_some(Message::ConnectTo(index)),
            p,
            true,
        );
        let body: Element<'_, Message> = {
            row![
                container(select).width(Length::FillPortion(3)),
                container(
                    column![
                        subtitle(crate::model::HOST_LABEL, p),
                        container(text(desktop::short_key(&host.public_key)).size(13))
                            .padding([9, 11])
                            .width(Length::Fill)
                            .style(move |_| p.well())
                    ]
                    .spacing(7)
                )
                .width(Length::FillPortion(4)),
                connect,
                host_menu(index, p)
            ]
            .spacing(16)
            .align_y(Alignment::Center)
            .into()
        };
        list = list.push(
            container(body)
                .padding(18)
                .width(Length::Fill)
                .style(move |_| p.card()),
        );
    }
    if app.book.hosts.is_empty() {
        list = list.push(card(
            column![
                icon(Kind::Computer, p.accent),
                title("Your first connection starts here", 24),
                subtitle("Save a host public key to add your computer.", p),
                action(
                    "Add a computer",
                    Some(Message::Navigate(Page::Add)),
                    p,
                    true
                )
            ]
            .spacing(18),
            p,
        ));
    }
    let body: Element<'_, Message> = list.into();
    column![header, Space::new().height(10), body]
        .spacing(16)
        .width(Length::Fill)
        .into()
}
fn add_host(app: &App, p: Palette) -> Element<'_, Message> {
    column![
        title("Add a computer", desktop::HEADING),
        subtitle("Give your host a name and paste its public key.", p),
        card(
            column![
                field(
                    "Computer name",
                    &app.edit.name,
                    "Studio PC",
                    Message::Name,
                    true
                ),
                field(
                    "Host public key",
                    &app.edit.key,
                    "Hex public key or npub",
                    Message::Key,
                    true
                ),
                row![
                    action("Cancel", Some(Message::Navigate(Page::Hosts)), p, false),
                    Space::new().width(Length::Fill),
                    action("Save computer", Some(Message::Add), p, true)
                ]
                .spacing(12)
            ]
            .spacing(22),
            p
        )
    ]
    .spacing(24)
    .into()
}
fn identity(app: &App, p: Palette) -> Element<'_, Message> {
    use evoparseq_core::pairing_qr;
    let mut panel = column![
        title("Your client public key", 20),
        text(desktop::compact_key(&app.public)).size(15),
        row![
            action("Copy client key", Some(Message::CopyKey), p, true),
            action(
                if app.pairing_qr.is_some() {
                    "Hide QR code"
                } else {
                    pairing_qr::SHOW
                },
                Some(Message::ToggleQr),
                p,
                false
            )
        ]
        .spacing(10)
    ]
    .spacing(16);
    if let Some(qr) = &app.pairing_qr {
        let side = qr.side as f32 * 4.;
        panel = panel.push(subtitle(pairing_qr::HINT, p)).push(
            iced::widget::canvas(super::icons::Qr(qr))
                .width(side)
                .height(side),
        );
    }
    let help = subtitle(
        "Add this public key to the host's permitted client setting. Keep the identity file on this device.",
        p,
    );
    column![
        title("My identity", desktop::HEADING),
        subtitle("Pair this client with your host.", p),
        card(panel.push(help), p)
    ]
    .spacing(24)
    .into()
}
fn version_updates(app: &App, p: Palette) -> Element<'_, Message> {
    use evoparseq_core::updates;
    card(
        column![
            title(updates::TITLE, 21),
            row![
                column![
                    title(format!("EvoParseq {}", updates::version()), 18),
                    text(app.updates.summary()).size(14).color(p.muted),
                ]
                .spacing(8)
                .width(Length::Fill),
                button(text(updates::CHECK).size(14))
                    .padding([11, 18])
                    .style(p.neutral_button())
                    .on_press_maybe(
                        (app.updates.phase != updates::Phase::Checking)
                            .then_some(Message::CheckUpdates(false))
                    ),
            ]
            .spacing(18)
            .align_y(Alignment::Center),
            row![
                title(updates::RELEASE_NOTES, 16),
                Space::new().width(Length::Fill),
                action(
                    updates::CHANGELOG,
                    Some(Message::OpenUpdate(false)),
                    p,
                    false
                ),
            ]
            .spacing(12)
            .align_y(Alignment::Center),
            container(
                scrollable(
                    container(
                        text(app.updates.notes())
                            .size(14)
                            .color(p.fg)
                            .width(Length::Fill)
                    )
                    .padding(iced::Padding {
                        right: 18.,
                        ..Default::default()
                    })
                    .width(Length::Fill)
                )
                .width(Length::Fill)
                .height(desktop::UPDATES_NOTES_HEIGHT)
                .style(move |theme, status| p.scroll(theme, status))
            )
            .padding(16)
            .width(Length::Fill)
            .style(move |_| p.well()),
            row![
                text(updates::MANUAL)
                    .size(13)
                    .color(p.muted)
                    .width(Length::Fill),
                action(
                    updates::DOWNLOAD,
                    app.updates
                        .release
                        .as_ref()
                        .map(|_| Message::OpenUpdate(true)),
                    p,
                    true
                ),
            ]
            .spacing(18)
            .align_y(Alignment::Center),
        ]
        .spacing(18)
        .width(Length::Fill),
        p,
    )
}
fn settings(app: &App, p: Palette) -> Element<'_, Message> {
    let (decoders, decoder) = desktop::gpu_choices(&app.edit.local_gpus, app.edit.decoder.as_ref());
    let enabled = !app.busy();
    let draft = &app.edit.network;
    let appearance = row![
        title("Appearance", 20),
        Space::new().width(Length::Fill),
        pick_list(
            Appearance::ALL,
            Some(app.book.appearance),
            Message::Appearance
        )
        .padding(10)
        .style(|theme, status| Palette::for_theme(theme).pick(status))
        .menu_style(|theme| Palette::for_theme(theme).menu())
    ]
    .align_y(Alignment::Center);
    let stream = video_settings(
        &app.edit.video,
        app.edit.slice_rows,
        (
            evoparseq_core::control::display_count(app.edit.defaults.display),
            Message::EditDisplay,
        ),
        Message::Resolution,
        [Message::Fps, Message::Bitrate, Message::SliceRows],
        enabled,
        p,
    );
    let route = desktop::ROUTES[draft.route.index()];
    let turn_editable = enabled && !draft.route.tailcat();
    let route_control: Element<'_, Message> = if turn_editable {
        pick_list(&desktop::ROUTES[..4], Some(route), |s| {
            Message::Route(s.into())
        })
        .padding(10)
        .style(|theme, status| Palette::for_theme(theme).pick(status))
        .menu_style(|theme| Palette::for_theme(theme).menu())
        .into()
    } else {
        container(text(route).size(15).color(p.muted))
            .padding(10)
            .style(move |_| p.well())
            .into()
    };
    let network = column![
        title("Network", 21),
        toggler(draft.route.tailcat())
            .label("Use Tailcat")
            .on_toggle_maybe(enabled.then_some(Message::Tailcat)),
        subtitle(draft.route.explanation(), p),
        row![
            text("Connection route").size(14),
            Space::new().width(Length::Fill),
            route_control
        ]
        .align_y(Alignment::Center),
        toggler(draft.port_mapping)
            .label(crate::network::MAP_LABEL)
            .on_toggle_maybe((enabled && draft.route.automatic()).then_some(Message::PortMapping)),
        subtitle(crate::network::MAP_HELP, p),
        toggler(draft.enabled && !draft.route.tailcat())
            .label(crate::network::ENABLE_LABEL)
            .on_toggle_maybe(turn_editable.then_some(Message::Turn)),
        field(
            crate::network::KEY_LABEL,
            &draft.key_id,
            "TURN Key ID",
            Message::KeyId,
            turn_editable
        ),
        column![
            text(crate::network::TOKEN_LABEL).size(13),
            text_input("Leave blank to keep your saved token", &draft.token)
                .secure(true)
                .style(|theme, status| Palette::for_theme(theme).input(status))
                .padding(12)
                .on_input_maybe(
                    turn_editable.then_some(|s| Message::Token(zeroize::Zeroizing::new(s)))
                )
        ]
        .spacing(8),
        row![
            field(
                crate::network::TTL_LABEL,
                &draft.ttl,
                "3600",
                Message::Ttl,
                turn_editable
            ),
            column![
                toggler(draft.cache)
                    .label(crate::network::CACHE_LABEL)
                    .on_toggle_maybe(turn_editable.then_some(Message::Cache)),
                toggler(draft.forget)
                    .label(crate::network::FORGET_LABEL)
                    .on_toggle_maybe(turn_editable.then_some(Message::Forget))
            ]
            .spacing(15)
        ]
        .spacing(18),
    ]
    .spacing(18);
    #[cfg(any(windows, target_os = "linux"))]
    let confirmed = {
        #[cfg(windows)]
        {
            true
        }
        #[cfg(target_os = "linux")]
        {
            draft.location_consent && (!app.scan_support.reconnect() || draft.wifi_reconnect)
        }
    };
    #[cfg(any(windows, target_os = "linux"))]
    let network = network
        .push(
            toggler(app.scan_support.available() && draft.pause_bgscan && confirmed)
                .label(crate::network::BGSCAN_LABEL)
                .on_toggle_maybe(
                    (enabled && app.scan_support.available()).then_some(Message::PauseBgscan),
                ),
        )
        .push(
            column![
                subtitle(crate::network::BGSCAN_HELP, p),
                subtitle(app.scan_support.label(), p),
                subtitle(app.scan_support.location_label(), p)
            ]
            .spacing(4),
        );
    #[cfg(any(windows, target_os = "linux"))]
    let network = if draft.pause_bgscan && (!app.scan_support.available() || !confirmed) {
        network.push(action(
            crate::network::CLEAR_WIFI_GUARD,
            enabled.then_some(Message::PauseBgscan(false)),
            p,
            false,
        ))
    } else {
        network
    };
    column![
        title("Settings", desktop::HEADING),
        subtitle(
            "Choose your appearance and the stream requested on your next connection.",
            p
        ),
        card(appearance, p),
        card(
            column![
                title("Stream", 21),
                column![
                    text("Capture input by default").size(13),
                    pick_list(
                        crate::session_controls::Capture::ALL,
                        Some(app.edit.controls.capture),
                        Message::DefaultCapture
                    )
                    .padding(12)
                    .width(Length::Fill)
                    .style(|theme, status| Palette::for_theme(theme).pick(status))
                    .menu_style(|theme| Palette::for_theme(theme).menu())
                ]
                .spacing(8)
                .width(Length::Fill),
                toggler(app.edit.controls.overlay_hidden)
                    .label(crate::session_controls::OVERLAY_HINT)
                    .on_toggle_maybe(enabled.then_some(Message::DefaultOverlayHidden)),
                subtitle(crate::session_controls::RELEASE_HINT, p),
                choice(
                    desktop::DECODER_GPU,
                    decoders,
                    decoder,
                    Message::Decoder,
                    enabled,
                    p
                ),
                choice(
                    if app.edit.video.evohevc {
                        "Video codec · NVIDIA host → Intel or AMD client · 8-bit SDR · Fixed QP 19/24"
                    } else {
                        "Video codec"
                    },
                    evoparseq_core::config::VideoCodec::ALL
                        .iter()
                        .map(|c| c.label().to_string())
                        .chain(cfg!(windows).then(|| desktop::EVOHEVC.to_string()))
                        .collect(),
                    app.edit.video.codec_label().into(),
                    Message::VideoCodec,
                    enabled,
                    p
                ),
                toggler(app.edit.zero_copy && app.edit.video.direct_surface_candidate())
                    .label("Require Zero copy · original decoder surfaces")
                    .on_toggle_maybe(
                        (enabled && app.edit.video.direct_surface_candidate())
                            .then_some(Message::ZeroCopy)
                    ),
                column![
                    toggler(app.edit.vrr)
                        .label("VRR · variable refresh rate")
                        .on_toggle_maybe(enabled.then_some(Message::Vrr)),
                    subtitle(desktop::VRR_HINT, p),
                ]
                .spacing(4)
                .width(Length::Fill),
                toggler(app.edit.video.full_chroma)
                    .label("4:4:4 · full chroma")
                    .on_toggle_maybe(
                        (enabled
                            && !app.edit.video.evohevc
                            && app.edit.video.codec == evoparseq_core::config::VideoCodec::Hevc)
                            .then_some(Message::FullChroma)
                    ),
                toggler(app.edit.video.ten_bit || app.edit.video.hdr)
                    .label("10-bit video · HEVC or AV1")
                    .on_toggle_maybe(
                        (enabled
                            && !app.edit.video.evohevc
                            && !app.edit.video.hdr
                            && app.edit.video.codec != evoparseq_core::config::VideoCodec::H264)
                            .then_some(Message::TenBit)
                    ),
                toggler(app.edit.video.hdr)
                    .label("HDR · requires an active HDR display")
                    .on_toggle_maybe(
                        (enabled
                            && !app.edit.video.evohevc
                            && app.edit.video.codec != evoparseq_core::config::VideoCodec::H264)
                            .then_some(Message::Hdr)
                    ),
                stream,
                choice(
                    "Keyboard and mouse",
                    desktop::INPUTS.iter().map(|s| s.to_string()).collect(),
                    desktop::INPUTS
                        .iter()
                        .enumerate()
                        .find(|(i, _)| crate::presentation::input_mode(*i)
                            == Some(app.edit.defaults.input))
                        .map_or("Off", |(_, s)| *s)
                        .into(),
                    Message::DefaultInput,
                    enabled,
                    p
                ),
                choice(
                    "Display",
                    desktop::DISPLAYS.iter().map(|s| s.to_string()).collect(),
                    desktop::display_label(app.edit.defaults.display).to_string(),
                    Message::DefaultDisplay,
                    enabled,
                    p
                ),
                choice(
                    "Audio codec",
                    evoparseq_core::audio::Codec::LABELS
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    app.edit.defaults.codec.label().into(),
                    Message::DefaultCodec,
                    enabled,
                    p
                ),
                toggler(app.edit.defaults.audio)
                    .label("Host audio")
                    .on_toggle_maybe(enabled.then_some(Message::DefaultAudio))
            ]
            .spacing(18),
            p
        ),
        card(network, p),
        version_updates(app, p),
        card(
            column![
                title("Logging", 21),
                toggler(crate::event_log::enabled())
                    .label("Save diagnostic log")
                    .on_toggle(Message::Logging),
                subtitle(
                    "Connection and performance metadata. No media content or credentials.",
                    p
                ),
                action(if app.exporting {"Saving…"} else {crate::log_export::LABEL}, (!app.exporting).then_some(Message::DownloadLogs),p,false),
                subtitle(if app.export_status.is_empty() {"Includes current and previous logs."} else {app.export_status.as_str()},p),
                text(app.log_path.display().to_string())
                    .size(12)
                    .color(p.muted),
            ]
            .spacing(12),
            p
        ),
        row![
            Space::new().width(Length::Fill),
            action(
                app.edit.save_label(),
                enabled.then_some(Message::Save),
                p,
                true
            )
        ]
    ]
    .spacing(22)
    .into()
}
fn device<'a>(
    label: &'static str,
    content: Element<'a, Message>,
) -> iced::widget::Row<'a, Message> {
    row![
        text(label).size(14),
        Space::new().width(Length::Fill),
        content
    ]
    .align_y(Alignment::Center)
}
fn separator<'a>(p: Palette) -> Element<'a, Message> {
    container(Space::new().height(20))
        .width(1)
        .style(move |_| container::Style {
            background: Some(p.line.into()),
            ..Default::default()
        })
        .into()
}
fn overlay(app: &App, mut p: Palette) -> Element<'_, Message> {
    let id = app.overlay.unwrap();
    if app.active.as_ref().is_some_and(|s| {
        s.window
            .overlay_collapsed
            .load(std::sync::atomic::Ordering::Acquire)
    }) {
        p.glass.a = 0.46;
        let handle = mouse_area(
            container(
                row![
                    text("⋮").size(14).color(p.muted),
                    compact_icon(Kind::Computer, p.fg),
                    text("Stream").size(11)
                ]
                .spacing(7)
                .align_y(Alignment::Center),
            )
            .center_y(Length::Fill)
            .width(Length::Fill),
        )
        .on_press(Message::Drag(id));
        return container(
            row![
                handle,
                button(text("⌄").size(18))
                    .padding([2, 8])
                    .style(p.button(false, false))
                    .on_press(Message::ToggleOverlay)
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .padding([0, 10])
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| p.glass())
        .into();
    }
    let control = |kind, label: &'static str, message, selected| {
        button(
            row![compact_icon(kind, p.fg), text(label).size(11)]
                .spacing(7)
                .align_y(Alignment::Center),
        )
        .padding([2, 8])
        .style(move |theme, status| {
            if selected {
                p.neutral_button()(theme, status)
            } else {
                p.button(false, false)(theme, status)
            }
        })
        .on_press(message)
    };
    let stream = mouse_area(
        container(
            row![compact_icon(Kind::Computer, p.fg), text("Stream").size(11)]
                .spacing(8)
                .align_y(Alignment::Center),
        )
        .padding([2, 8]),
    )
    .on_press(Message::Drag(id));
    let pill = row![
        stream,
        button(compact_icon(Kind::Hide, p.fg))
            .padding(2)
            .style(p.button(false, false))
            .on_press(Message::ToggleOverlay),
        Space::new().width(Length::Fill),
        separator(p),
        control(Kind::Settings, "Settings", Message::Expand, app.expanded),
        separator(p),
        control(Kind::Stats, "Stats", Message::Stats, app.stats),
        separator(p),
        control(Kind::Fullscreen, "Fullscreen", Message::Fullscreen, false),
        separator(p),
        button(
            text("Disconnect")
                .size(11)
                .color(iced::Color::from_rgb8(239, 111, 111))
        )
        .padding([2, 8])
        .style(p.button(false, false))
        .on_press(Message::Disconnect)
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    container(
        container(pill)
            .padding(2)
            .center_y(Length::Fill)
            .style(move |_| p.glass()),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}
fn metric_row(
    metric: crate::presentation::Metric,
    p: Palette,
) -> iced::widget::Row<'static, Message> {
    let unit = if metric.value == "N/A" {
        ""
    } else {
        metric.unit
    };
    row![
        text(metric.label).size(13).color(p.muted),
        Space::new().width(Length::Fill),
        title(metric.value, 15),
        text(unit).size(11).color(p.muted)
    ]
    .spacing(7)
    .align_y(Alignment::Center)
}
fn flyout(app: &App, p: Palette) -> Element<'_, Message> {
    let mut body = column![];
    if app.expanded {
        if let Some(panel) = app.panel() {
            let state = panel.state();
            let stats = panel.stats.lock().unwrap().clone();
            let status = stats.as_ref().and_then(|s| s.video);

            let waiting =
                status.is_some_and(|s| s.pending || s.requested != *panel.video.lock().unwrap());
            let companions = stats.as_ref().and_then(|s| s.companion_sizes);
            let count = if companions.is_some() {
                panel.active_display_count()
            } else {
                1
            };
            let index = app.live_video.selected_display.min(count - 1);
            let mode_label = if let Some((w, h)) = app.live_video.unsupported[index] {
                format!("{w} × {h} unavailable · Previous mode retained")
            } else {
                match (index, companions) {
                    (1..=2, Some(modes)) => desktop::companion_label(modes[index - 1]),
                    _ => crate::presentation::mode_label(stats.as_ref(), waiting),
                }
            };
            let permissions = stats.as_ref().map_or([false; 3], |s| s.permissions);
            let input = desktop::INPUTS
                .iter()
                .find(|label| {
                    desktop::INPUTS
                        .iter()
                        .position(|v| v == *label)
                        .and_then(crate::presentation::input_mode)
                        == Some(state.input)
                })
                .copied()
                .unwrap_or("Off");
            let display = desktop::display_label(state.display);
            let input_control: Element<'_, Message> = if permissions[0] {
                pick_list(desktop::INPUTS, Some(input), |s| Message::Input(s.into()))
                    .padding(10)
                    .style(|theme, status| Palette::for_theme(theme).pick(status))
                    .menu_style(|theme| Palette::for_theme(theme).menu())
                    .into()
            } else {
                text("Not permitted by host").size(13).color(p.muted).into()
            };
            let display_control: Element<'_, Message> = if permissions[2] {
                pick_list(
                    &desktop::DISPLAYS[..if panel
                        .multiple_displays
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        5
                    } else {
                        3
                    }],
                    Some(display),
                    |s| Message::Display(s.into()),
                )
                .padding(10)
                .style(|theme, status| Palette::for_theme(theme).pick(status))
                .menu_style(|theme| Palette::for_theme(theme).menu())
                .into()
            } else {
                text("Not permitted by host").size(13).color(p.muted).into()
            };
            let audio =
                toggler(state.audio).on_toggle_maybe(permissions[1].then_some(Message::Audio));
            body = body.push(
                container(
                    scrollable(
                        container(
                            column![
                                title("Session controls", 18),
                                column![
                                    text("Capture input").size(13).color(if permissions[0] {
                                        p.fg
                                    } else {
                                        p.muted
                                    }),
                                    if permissions[0] {
                                        Element::<Message>::from(
                                            pick_list(
                                                crate::session_controls::Capture::ALL,
                                                app.active
                                                    .as_ref()
                                                    .map(|s| s.window.controls().capture),
                                                Message::Capture,
                                            )
                                            .padding(12)
                                            .width(Length::Fill)
                                            .style(|theme, status| {
                                                Palette::for_theme(theme).pick(status)
                                            })
                                            .menu_style(|theme| Palette::for_theme(theme).menu()),
                                        )
                                    } else {
                                        container(text("Off").size(14).color(p.muted))
                                            .padding(12)
                                            .width(Length::Fill)
                                            .into()
                                    }
                                ]
                                .spacing(8)
                                .width(Length::Fill),
                                subtitle(
                                    if permissions[0] {
                                        crate::session_controls::RELEASE_HINT
                                    } else if stats.is_some() {
                                        "Spectator mode · Input disabled by host"
                                    } else {
                                        "Waiting for host permissions"
                                    },
                                    p
                                ),
                                video_settings(
                                    &app.live_video,
                                    app.live_slice_rows,
                                    (count, Message::LiveDisplay),
                                    Message::LiveResolution,
                                    [
                                        Message::LiveFps,
                                        Message::LiveBitrate,
                                        Message::LiveSliceRows
                                    ],
                                    !waiting,
                                    p
                                ),
                                device(
                                    "Fix FPS",
                                    toggler(
                                        panel.fixed_fps.load(std::sync::atomic::Ordering::Acquire)
                                    )
                                    .on_toggle_maybe(
                                        stats
                                            .as_ref()
                                            .and_then(|s| s.fixed_fps)
                                            .map(|_| Message::FixedFps)
                                    )
                                    .into()
                                ),
                                subtitle(mode_label, p),
                                device("Keyboard and mouse", input_control),
                                device("Host audio", audio.into()),
                                row![
                                    text(format!("Local {}%", panel.local_audio.level()))
                                        .size(14)
                                        .width(83),
                                    iced::widget::slider(
                                        0..=100,
                                        panel.local_audio.level(),
                                        Message::Volume
                                    ),
                                    button(
                                        text(if panel.local_audio.muted() {
                                            "Unmute"
                                        } else {
                                            "Mute"
                                        })
                                        .size(14)
                                    )
                                    .style(p.button(panel.local_audio.muted(), false))
                                    .on_press(Message::Mute(!panel.local_audio.muted()))
                                ]
                                .spacing(10)
                                .align_y(Alignment::Center),
                                choice(
                                    "Audio codec",
                                    evoparseq_core::audio::Codec::LABELS
                                        .iter()
                                        .map(|s| s.to_string())
                                        .collect(),
                                    state.codec.label().into(),
                                    Message::AudioCodec,
                                    permissions[1],
                                    p
                                ),
                                device("Display", display_control),
                            ]
                            .spacing(17),
                        )
                        .padding(iced::Padding {
                            right: desktop::SCROLL_GUTTER,
                            ..iced::Padding::ZERO
                        }),
                    )
                    .style(|theme, status| Palette::for_theme(theme).scroll(theme, status))
                    .height(Length::Fill),
                )
                .padding(22)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(move |_| p.glass()),
            );
        }
    } else if app.stats {
        if let Some(panel) = app.panel() {
            let stats = panel.stats.lock().unwrap();
            let mut client = app
                .active
                .as_ref()
                .and_then(|s| s.window.video_report.lock().unwrap().clone());
            if let Some(report) = &mut client {
                report.throughput = app.throughput;
            }
            let groups = crate::presentation::stats_groups(panel, stats.as_ref(), client.as_ref());
            let mut cards = column![title("Connection stats", 18)].spacing(14);
            for group in groups {
                let mut values = column![subtitle(group.title, p)].spacing(10);
                if let Some(process) = group.process {
                    let open = app.engines[process.side.index()];
                    let [cpu, gpu] = process.summary();
                    values = values.push(metric_row(cpu, p)).push(
                        button(
                            row![
                                text(if open { "▾" } else { "▸" }).size(14).color(p.accent),
                                metric_row(gpu, p)
                            ]
                            .spacing(5)
                            .align_y(Alignment::Center),
                        )
                        .width(Length::Fill)
                        .padding([3, 0])
                        .style(p.button(false, false))
                        .on_press(Message::Engines(process.side)),
                    );
                    if open {
                        let mut detail =
                            column![subtitle("Busiest engine per type · all GPUs", p)].spacing(7);
                        for engine in process.engines() {
                            detail = detail.push(metric_row(engine, p));
                        }
                        values = values.push(
                            container(detail)
                                .width(Length::Fill)
                                .padding(10)
                                .style(move |_| p.well()),
                        );
                    }
                    values = values.push(rule::horizontal(1));
                }
                for metric in group.values {
                    values = values.push(metric_row(metric, p));
                }
                cards = cards.push(
                    container(values)
                        .padding(14)
                        .width(Length::Fill)
                        .style(move |_| p.well()),
                );
            }
            body = body.push(
                container(
                    scrollable(container(cards).padding(iced::Padding {
                        right: desktop::SCROLL_GUTTER,
                        ..iced::Padding::ZERO
                    }))
                    .style(|theme, status| Palette::for_theme(theme).scroll(theme, status))
                    .height(300),
                )
                .padding(20)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(move |_| p.glass()),
            );
        }
    }

    container(body.height(Length::Fill))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}
#[cfg(all(windows, any(test, feature = "ui-preview")))]
pub(super) fn overlay_preview(app: &App) -> Element<'_, Message> {
    let p = Palette::new(app.book.appearance);
    column![
        container(overlay(app, p)).height(desktop::OVERLAY_COLLAPSED),
        row![
            Space::new().width(Length::Fill),
            container(flyout(app, p))
                .width(404)
                .height(desktop::OVERLAY_EXPANDED)
        ]
    ]
    .into()
}
