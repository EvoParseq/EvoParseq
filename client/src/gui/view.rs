use super::{
    app::{App, Message},
    icons::{icon, Kind},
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
fn choice<'a>(
    label: &'static str,
    options: Vec<String>,
    selected: String,
    send: fn(String) -> Message,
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
        container(text(selected).size(15).color(p.muted))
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
pub fn view(app: &App, id: iced::window::Id) -> Element<'_, Message> {
    let p = Palette::new(app.book.appearance);
    if app.overlay == Some(id) {
        return overlay(app, p);
    }
    if app.flyout == Some(id) {
        return flyout(app, p);
    }
    let dots = row![
        button(text("●").size(21).color(iced::Color::from_rgb8(
            desktop::WINDOW_BUTTON_COLORS[0][0],
            desktop::WINDOW_BUTTON_COLORS[0][1],
            desktop::WINDOW_BUTTON_COLORS[0][2]
        )))
        .padding(2)
        .style(button::text)
        .on_press(Message::Close(app.main)),
        button(text("●").size(21).color(iced::Color::from_rgb8(
            desktop::WINDOW_BUTTON_COLORS[1][0],
            desktop::WINDOW_BUTTON_COLORS[1][1],
            desktop::WINDOW_BUTTON_COLORS[1][2]
        )))
        .padding(2)
        .style(button::text)
        .on_press(Message::Minimize),
        button(text("●").size(21).color(iced::Color::from_rgb8(
            desktop::WINDOW_BUTTON_COLORS[2][0],
            desktop::WINDOW_BUTTON_COLORS[2][1],
            desktop::WINDOW_BUTTON_COLORS[2][2]
        )))
        .padding(2)
        .style(button::text)
        .on_press(Message::Maximize)
    ]
    .spacing(7);
    let drag = mouse_area(
        container(
            row![
                title("EvoParseq", 20),
                Space::new().width(10),
                subtitle("Remote Desktop Client", p),
                Space::new().width(Length::Fill)
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([12, 18]),
    );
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
        .padding(10)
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
    .padding([10, 18])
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
            .align_y(Alignment::Center)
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
    .style(move |_| p.sidebar());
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
                text(error)
                    .size(14)
                    .color(iced::Color::from_rgb8(235, 111, 111)),
            )
            .padding(14)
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
            background: Some(iced::Color { a: 0.94, ..p.bg }.into()),
            text_color: Some(p.fg),
            ..Default::default()
        })
    ];
    container(
        column![
            container(caption).style(move |_| {
                let mut s = p.glass();
                s.border.radius = iced::border::Radius {
                    top_left: 22.,
                    top_right: 22.,
                    bottom_left: 0.,
                    bottom_right: 0.,
                };
                s.shadow = Default::default();
                s
            }),
            rule::horizontal(1),
            main
        ]
        .height(Length::Fill),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .style(move |_| {
        let mut s = p.card();
        s.background = Some(p.bg.into());
        s.border.radius = 22.into();
        s
    })
    .into()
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
    column![
        title("Computer details", desktop::HEADING),
        subtitle(host.name.clone(), p),
        card(
            column![
                subtitle(crate::model::HOST_LABEL, p),
                text(&host.public_key).size(15),
                row![
                    action("Back", Some(Message::Navigate(Page::Hosts)), p, false),
                    action("Copy key", Some(Message::CopyHost), p, false),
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
        let selected = app.edit.selected == Some(index);
        let color = if index % 2 == 0 {
            p.accent
        } else if app.book.appearance == Appearance::Light {
            iced::Color::from_rgb8(123, 105, 203)
        } else {
            p.muted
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
                    "Saved computer"
                },
                p
            )
        ]
        .spacing(7);
        let identity = if app.book.appearance == Appearance::Dark {
            column![
                title(host.name.clone(), 20),
                subtitle(desktop::short_key(&host.public_key), p)
            ]
        } else {
            name
        };
        let select = button(row![glyph, identity].spacing(16).align_y(Alignment::Center))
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
        let body: Element<'_, Message> = if app.book.appearance == Appearance::Light {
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
        } else {
            row![select, connect]
                .spacing(16)
                .align_y(Alignment::Center)
                .into()
        };
        list = list.push(
            container(body)
                .padding(18)
                .width(Length::Fill)
                .style(move |_| {
                    let mut s = p.card();
                    if selected && p.appearance == Appearance::Dark {
                        s.border.color = p.accent;
                        s.border.width = 1.2;
                    }
                    s
                }),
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
    let body: Element<'_, Message> = if app.book.appearance == Appearance::Dark {
        let detail = if let Some((index, host)) = app
            .edit
            .selected
            .and_then(|i| app.book.hosts.get(i).map(|h| (i, h)))
        {
            card(
                column![
                    row![
                        icon(Kind::Computer, p.muted),
                        column![
                            title(host.name.clone(), 22),
                            subtitle(
                                if app.is_active_host(&host.public_key) {
                                    status(app)
                                } else {
                                    "Saved computer"
                                },
                                p
                            )
                        ]
                        .spacing(7),
                        Space::new().width(Length::Fill),
                        host_menu(index, p)
                    ]
                    .spacing(10)
                    .align_y(Alignment::Center),
                    Space::new().height(10),
                    subtitle(crate::model::HOST_LABEL, p),
                    container(
                        row![
                            text(desktop::short_key(&host.public_key)).size(13),
                            Space::new().width(Length::Fill),
                            button(icon(Kind::Copy, p.muted))
                                .padding(0)
                                .style(p.button(false, false))
                                .on_press(Message::CopyHost)
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center)
                    )
                    .padding([10, 12])
                    .style(move |_| p.well()),
                    button(
                        row![
                            icon(Kind::Computer, iced::Color::WHITE),
                            text("Connect").size(15)
                        ]
                        .spacing(10)
                        .align_y(Alignment::Center)
                    )
                    .padding(11)
                    .width(Length::Fill)
                    .style(p.button(true, false))
                    .on_press_maybe((!app.busy()).then_some(Message::Connect))
                ]
                .spacing(18),
                p,
            )
        } else {
            card(
                column![
                    title("Choose a computer", 22),
                    subtitle("Select a saved host to see its key and connect.", p)
                ]
                .spacing(16),
                p,
            )
        };
        row![
            container(list).width(Length::Fill),
            container(detail).width(310)
        ]
        .spacing(22)
        .into()
    } else {
        list.into()
    };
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
    column![title("My identity",desktop::HEADING),subtitle("Pair this client with your host.",p),
        card(column![title("Your client public key",20),text(&app.public).size(15),subtitle("Add this public key to the host's permitted client setting. Keep the identity file on this device.",p),action("Copy client key",Some(Message::CopyKey),p,true)].spacing(20),p)
    ].spacing(24).into()
}
fn settings(app: &App, p: Palette) -> Element<'_, Message> {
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
    let resolution = app.edit.video.resolution();
    let stream = row![
        choice(
            "Resolution",
            desktop::choices(&desktop::RESOLUTIONS, &resolution),
            resolution,
            Message::Resolution,
            enabled,
            p
        ),
        choice(
            "FPS",
            desktop::choices(&desktop::FRAME_RATES, &app.edit.video.fps),
            app.edit.video.fps.clone(),
            Message::Fps,
            enabled,
            p
        ),
        choice(
            "Bitrate · Mbps",
            desktop::choices(&desktop::BITRATES, &app.edit.video.bitrate),
            app.edit.video.bitrate.clone(),
            Message::Bitrate,
            enabled,
            p
        )
    ]
    .spacing(14);
    let route = desktop::ROUTES[draft.route.index()];
    let route_control: Element<'_, Message> = if enabled {
        pick_list(desktop::ROUTES, Some(route), |s| Message::Route(s.into()))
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
        subtitle(
            "Direct preferred, with optional Cloudflare TURN fallback.",
            p
        ),
        row![
            text("Connection route").size(14),
            Space::new().width(Length::Fill),
            route_control
        ]
        .align_y(Alignment::Center),
        toggler(draft.enabled)
            .label(crate::network::ENABLE_LABEL)
            .on_toggle_maybe(enabled.then_some(Message::Turn)),
        field(
            crate::network::KEY_LABEL,
            &draft.key_id,
            "TURN Key ID",
            Message::KeyId,
            enabled
        ),
        column![
            text(crate::network::TOKEN_LABEL).size(13),
            text_input("Leave blank to keep your saved token", &draft.token)
                .secure(true)
                .style(|theme, status| Palette::for_theme(theme).input(status))
                .padding(12)
                .on_input_maybe(enabled.then_some(|s| Message::Token(zeroize::Zeroizing::new(s))))
        ]
        .spacing(8),
        row![
            field(
                crate::network::TTL_LABEL,
                &draft.ttl,
                "3600",
                Message::Ttl,
                enabled
            ),
            column![
                toggler(draft.cache)
                    .label(crate::network::CACHE_LABEL)
                    .on_toggle_maybe(enabled.then_some(Message::Cache)),
                toggler(draft.forget)
                    .label(crate::network::FORGET_LABEL)
                    .on_toggle_maybe(enabled.then_some(Message::Forget))
            ]
            .spacing(15)
        ]
        .spacing(18),
    ]
    .spacing(18);
    column![title("Settings",desktop::HEADING),subtitle("Choose your appearance and the stream requested on your next connection.",p),
        card(appearance,p),card(column![title("Stream",21),stream,subtitle("Session display controls change the host's active monitor after it grants permission.",p)].spacing(18),p),
        card(network,p),row![Space::new().width(Length::Fill),action("Save settings",enabled.then_some(Message::Save),p,true)]
    ].spacing(22).into()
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
fn overlay(app: &App, p: Palette) -> Element<'_, Message> {
    let id = app.overlay.unwrap();
    if app.active.as_ref().is_some_and(|s| {
        s.window
            .overlay_collapsed
            .load(std::sync::atomic::Ordering::Acquire)
    }) {
        return button(
            row![icon(Kind::Computer, p.fg), text("›").size(21)]
                .spacing(4)
                .align_y(Alignment::Center),
        )
        .padding(9)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(p.neutral_button())
        .on_press(Message::ToggleOverlay)
        .into();
    }
    let control = |kind, label: &'static str, message, selected| {
        button(
            row![icon(kind, p.fg), text(label).size(13)]
                .spacing(7)
                .align_y(Alignment::Center),
        )
        .padding([7, 10])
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
            row![icon(Kind::Computer, p.fg), text("Stream").size(13)]
                .spacing(8)
                .align_y(Alignment::Center),
        )
        .padding([7, 10]),
    )
    .on_press(Message::Drag(id));
    let pill = row![
        stream,
        button(icon(Kind::Hide, p.fg))
            .padding(8)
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
                .size(13)
                .color(iced::Color::from_rgb8(239, 111, 111))
        )
        .padding([8, 12])
        .style(p.button(false, false))
        .on_press(Message::Disconnect)
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    container(
        container(pill)
            .padding(6)
            .center_y(Length::Fill)
            .style(move |_| p.glass()),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}
fn flyout(app: &App, p: Palette) -> Element<'_, Message> {
    let mut body = column![];
    if app.expanded {
        if let Some(panel) = app.panel() {
            let state = panel.state();
            let stats = panel.stats.lock().unwrap().clone();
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
            let display = desktop::DISPLAYS
                .get(state.display as usize)
                .copied()
                .unwrap_or("Physical");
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
                pick_list(desktop::DISPLAYS, Some(display), |s| {
                    Message::Display(s.into())
                })
                .padding(10)
                .style(|theme, status| Palette::for_theme(theme).pick(status))
                .menu_style(|theme| Palette::for_theme(theme).menu())
                .into()
            } else {
                text("Not permitted by host").size(13).color(p.muted).into()
            };
            let audio =
                toggler(state.audio).on_toggle_maybe(permissions[1].then_some(Message::Audio));
            let metrics = stats
                .as_ref()
                .map(crate::presentation::host_metrics)
                .unwrap_or_else(|| "Host telemetry N/A".into());
            body = body.push(
                container(
                    column![
                        title("Session controls", 18),
                        device("Keyboard and mouse", input_control),
                        device("Host audio", audio.into()),
                        device("Display", display_control),
                        rule::horizontal(1),
                        subtitle(metrics, p),
                    ]
                    .spacing(17),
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
            let local = app
                .active
                .as_ref()
                .unwrap()
                .window
                .local
                .lock()
                .unwrap()
                .clone();
            let metrics = crate::presentation::connection_stats(panel, stats.as_ref(), &local);
            body = body.push(
                container(
                    scrollable(text(metrics).size(13))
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
#[cfg(any(test, feature = "ui-preview"))]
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
