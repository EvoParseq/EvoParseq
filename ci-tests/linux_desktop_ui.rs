//! Run the actual desktop views and controller without a GPU, account or profile.
use super::*;

#[test]
fn local_playback_and_monitor_events_stay_in_the_active_session() {
    let mut app = App::fixture(PathBuf::new(), Book::default(), window::Id::unique());
    app.edit.defaults.display = 5;
    let _ = app.update(Message::EditDisplay(1));
    let _ = app.update(Message::Resolution(1, "1280 × 720".into()));
    assert_eq!(app.edit.video.resolution_options(1).1, "1280 × 720");
    app.edit.page = Page::Settings;
    let _ = view::view(&app, app.main);
    let session = platform::Session::fixture();
    let panel = session.window.panel.clone();
    let _ = app.update(Message::Started(Arc::new(std::sync::Mutex::new(Some(Ok(
        session,
    ))))));
    let id = app.overlay.unwrap();
    let host_audio = panel.state().audio;
    let _ = app.update(Message::Volume(37));
    let _ = app.update(Message::Mute(true));
    assert_eq!(panel.local_audio.gain(), 0);
    let _ = app.update(Message::Mute(false));
    assert_eq!(panel.local_audio.gain(), 37);
    assert_eq!(panel.state().audio, host_audio);
    let _ = app.update(Message::LiveDisplay(0));
    let _ = app.update(Message::LiveResolution(1, "1280 × 720".into()));
    assert_eq!(app.live_video.resolution(), "1920 × 1080");
    let _ = app.update(Message::LiveResolution(0, desktop::FOLLOW.into()));
    let _ = app.monitor_tasks();
    let _ = app.update(Message::MonitorPixels(window::Id::unique(), 0, (1280, 720)));
    assert_eq!(app.live_video.monitors[0], None);
    let _ = app.update(Message::MonitorPixels(id, 0, (1920, 1200)));
    assert_eq!(panel.video_group().unwrap().0.video.height, 1200);
    let _ = app.update(Message::LiveResolution(0, "1280 × 720".into()));
    let _ = app.update(Message::MonitorPixels(id, 0, (1920, 1080)));
    assert_eq!(panel.video_group().unwrap().0.video.width, 1280);
    assert_eq!(app.book.video.width, 1920);
}
#[test]
fn desktop_pages_use_the_same_model_without_saving_drafts() {
    let mut app = App::fixture(PathBuf::new(), Book::default(), window::Id::unique());
    let saved = serde_json::to_value(&app.book).unwrap();
    for page in [
        Page::Hosts,
        Page::Settings,
        Page::Identity,
        Page::Add,
        Page::Details,
    ] {
        app.edit.page = page;
        let _view = view::view(&app, app.main);
    }
    assert_eq!(saved, serde_json::to_value(&app.book).unwrap());
    assert!(app.panel().is_none());
    assert!(app.throughput.is_none());
}
#[test]
fn stream_has_one_resizable_transparent_window() {
    let settings = stream_settings();
    assert!(settings.transparent && settings.visible && settings.resizable);
    assert!(!settings.exit_on_close_request && !settings.decorations);
    assert_eq!(settings.size, crate::stream_layout::Layout::default().size);
}
#[test]
fn updates_are_scoped_to_the_linux_package() {
    use evoparseq_core::updates::*;
    let tag = format!("v{}", version());
    let link = format!("{REPOSITORY}/releases/download/{tag}/EvoParseq-Linux-{tag}-x86_64.flatpak");
    assert!(allowed_url(&link));
    assert!(!allowed_url(&link.replace("x86_64", "untrusted")));
}

#[test]
fn camera_transitions_respect_permissions_and_explicit_input() {
    use evoparseq_core::control::{Stats, ABSOLUTE, RELATIVE};
    let window = platform::Window::new(Default::default());
    let panel = &window.panel;
    let follow = || crate::session_controls::follow_host_input(panel, &window.automatic_input);
    panel.change(|s| {
        s.input = ABSOLUTE;
        s.x = 100;
        s.y = 500;
    });
    assert!(!follow());
    *panel.stats.lock().unwrap() = Some(Stats {
        cursor: Some(0),
        ..Default::default()
    });
    assert!(!follow());
    panel.stats.lock().unwrap().as_mut().unwrap().permissions[0] = true;
    assert!(follow());
    let state = panel.state();
    assert_eq!((state.input, state.x, state.y), (RELATIVE, 0, 0));
    panel.stats.lock().unwrap().as_mut().unwrap().cursor = Some(1);
    panel.change(|s| s.buttons = 1);
    assert!(!follow());
    panel.release();
    window.manual_input(RELATIVE);
    assert!(!follow());
    window.manual_input(ABSOLUTE);
    panel.change(|s| s.input = ABSOLUTE);
    panel.stats.lock().unwrap().as_mut().unwrap().cursor = Some(0);
    assert!(!follow());
    assert_eq!(panel.state().input, ABSOLUTE);
    let mut controls = window.controls();
    controls.overlay_hidden = true;
    window.set_controls(controls);
    window.toggle_overlay();
    assert!(window.controls().overlay_hidden);
    window.request_stop();
    assert!(!window.controller_active());
}

#[test]
fn av1_hdr_preferences_survive_loading_without_enabling_evohevc() {
    use evoparseq_core::config::{Video, VideoCodec};
    let mut video = Video {
        codec: VideoCodec::Av1,
        hdr: true,
        ten_bit: true,
        ..Default::default()
    };
    let size = (video.width, video.height);
    platform::normalize_video(&mut video);
    assert_eq!(video.codec, VideoCodec::Av1);
    assert!(video.ten_bit && video.hdr);
    assert_eq!((video.width, video.height), size);
    video.evohevc = true;
    platform::normalize_video(&mut video);
    assert!(!video.evohevc);
}

#[test]
fn input_shortcut_restores_capture_only_when_authorized() {
    use crate::session_controls::Capture;
    use evoparseq_core::control::{Stats, ABSOLUTE, RELATIVE};
    let window = platform::Window::new(Default::default());
    let panel = &window.panel;
    window
        .focused
        .store(true, std::sync::atomic::Ordering::Release);
    let mut controls = window.controls();
    controls.capture = Capture::Both;
    window.set_controls(controls);
    panel.change(|s| s.input = ABSOLUTE);
    window.toggle_input();
    assert_eq!(panel.state().input, ABSOLUTE);
    *panel.stats.lock().unwrap() = Some(Stats {
        permissions: [true, false, false],
        ..Default::default()
    });
    for _ in 0..2 {
        panel.change(|s| {
            s.key(29, true);
            s.buttons = 1;
        });
        window.toggle_input();
        assert_eq!(panel.state().input, RELATIVE);
        assert!(window.controller_active());
        assert_eq!(window.controls().capture, Capture::Both);
        assert!(!panel.state().pressed(29));
        assert_eq!(panel.state().buttons, 0);
        window.toggle_input();
        assert_eq!(panel.state().input, ABSOLUTE);
        assert_eq!(window.controls().capture, Capture::None);
        panel.stats.lock().unwrap().as_mut().unwrap().cursor = Some(0);
        assert!(!crate::session_controls::follow_host_input(
            panel,
            &window.automatic_input
        ));
        assert!(!window.controller_active());
    }
    window.manual_input(ABSOLUTE);
    assert!(window.controller_active());
    window.request_stop();
    assert!(!window.controller_active());
}

#[test]
fn active_stream_uses_the_desktop_bar_flyouts_and_compact_dimensions() {
    let mut app = App::fixture(PathBuf::new(), Book::default(), window::Id::unique());
    let session = platform::Session::fixture();
    let stream = session.window.clone();
    let result = Arc::new(std::sync::Mutex::new(Some(Ok(session))));
    let _ = app.update(Message::Started(result));
    let bar = app.overlay.unwrap();
    assert!(!app.compact);
    let _ = view::view(&app, bar);
    for action in [Message::Expand, Message::Stats] {
        let _ = app.update(action);
        assert!(app.flyout.is_none());
        let rect = app.layout.flyout.unwrap();
        assert_eq!(
            rect.x + rect.width,
            app.layout.bar.unwrap().x + desktop::OVERLAY_WIDTH
        );
        assert!(app.layout.local(rect.center()));
        let _ = view::view(&app, bar);
        let _ = app.update(Message::ToggleOverlay);
        let _ = app.tick();
        assert!(app.compact);
        assert!(app.flyout.is_none());
        assert_eq!(desktop::overlay_dimensions(false, app.compact), (156., 44.));
        let _ = view::view(&app, bar);
        let _ = app.update(Message::ToggleOverlay);
        let _ = app.tick();
        assert_eq!(desktop::overlay_dimensions(false, app.compact), (744., 44.));
    }
    let mut controls = stream.controls();
    controls.overlay_hidden = true;
    stream.set_controls(controls);
    let _ = app.tick();
    assert_eq!(app.overlay, Some(bar));
    assert!(app.layout.bar.is_none());
    controls.overlay_hidden = false;
    stream.set_controls(controls);
    let _ = app.tick();
    assert_eq!(app.overlay, Some(bar));
    use iced::{Point, Size};
    let _ = app.update(Message::Resized(bar, Size::new(1024., 600.)));
    assert_eq!(app.layout.video_size(), (1024, 565));
    let _ = app.update(Message::StreamScale(bar, 1.5));
    assert_eq!(app.layout.buffer_size(), (1536, 848));
    let _ = app.update(Message::StreamScale(bar, f32::NAN));
    assert_eq!(app.layout.scale, 1.5);
    assert_eq!(app.layout.video_size(), (1024, 565));
    assert!(app.layout.local(Point::new(30., 10.)));
    assert!(!app.layout.local(Point::new(500., 300.)));
    let _ = app.update(Message::Drag(bar));
    let _ = app.subscription();
    for p in [Point::new(180., 60.), Point::new(-200., 900.)] {
        let _ = app.update(Message::OverlayMotion(bar, Some(p)));
    }
    let _ = app.update(Message::OverlayMotion(bar, None));
    let rect = app.layout.bar.unwrap();
    assert_eq!((rect.x, rect.y + rect.height), (0., 600.));
    assert_eq!(*stream.layout.lock().unwrap(), app.layout);
    stream.fullscreen();
    let _ = app.tick();
    assert_eq!(app.layout.video_size(), (1024, 600));
    let _ = view::view(&app, bar);
    *stream.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
        permissions: [true, false, false],
        cursor: Some(0),
        ..Default::default()
    });
    let _ = app.update(Message::Input(desktop::INPUTS[1].into()));
    assert!(!crate::session_controls::follow_host_input(
        &stream.panel,
        &stream.automatic_input
    ));
    assert_eq!(
        stream.panel.state().input,
        evoparseq_core::control::ABSOLUTE
    );
    let _ = app.update(Message::Close(bar));
    assert!(stream.closing.load(std::sync::atomic::Ordering::Acquire));
    assert!(!app.quitting);
    assert!(stream.take_parent().is_err());
}

#[test]
fn secondary_windows_wait_for_attachment_and_retire_without_the_primary() {
    use std::sync::atomic::Ordering;
    let mut app = App::fixture(PathBuf::new(), Book::default(), window::Id::unique());
    let mut session = platform::Session::fixture();
    Arc::get_mut(&mut session.window).unwrap().zero_copy = true;
    let w = session.window.clone();
    w.panel.configure(Default::default()).unwrap();
    let result = Arc::new(std::sync::Mutex::new(Some(Ok(session))));
    let _ = app.update(Message::Started(result));
    w.panel.multiple_displays.store(true, Ordering::Release);
    w.panel.change(|s| s.display = 5);
    let _ = app.tick();
    let ids: Vec<_> = app.active.as_ref().unwrap().ids().collect();
    assert_eq!(ids.len(), 2);
    for (i, &id) in ids.iter().enumerate() {
        assert!(w.child(i + 1).is_none());
        let _ = app.update(Message::Opened(id));
        let _ = app.update(Message::Resized(id, iced::Size::new(960., 600.)));
        let _ = app.update(Message::StreamScale(id, 1.25));
        let _ = view::view(&app, id);
        let child = app.secondary(id).unwrap();
        assert_eq!(child.layout.lock().unwrap().scale, 1.25);
        assert!(child.zero_copy);
        assert_eq!(child.index, i + 1);
    }
    let _ = app.update(Message::Close(ids[0]));
    assert_eq!(w.count(), 1);
    let _ = app.tick();
    assert!(!w.closing.load(Ordering::Acquire));
}
