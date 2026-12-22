//! Run the actual desktop views and controller without a GPU, account or profile.
use super::*;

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
fn overlay_is_translucent_and_closes_without_exiting() {
    for expanded in [false, true] {
        let (w, h) = desktop::overlay_size(expanded);
        let settings = overlay_settings(w, h);
        assert!(settings.transparent && settings.visible);
        assert!(!settings.exit_on_close_request && !settings.decorations && !settings.resizable);
        assert_eq!(settings.size, iced::Size::new(w, h));
    }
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
    assert!(follow());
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
fn incompatible_saved_video_keeps_resolution_and_bit_depth() {
    use evoparseq_core::config::{Video, VideoCodec};
    let mut video = Video {
        codec: VideoCodec::Av1,
        hdr: true,
        ten_bit: true,
        ..Default::default()
    };
    let size = (video.width, video.height);
    platform::normalize_video(&mut video);
    assert_eq!(video.codec, VideoCodec::Hevc);
    assert!(video.ten_bit && !video.hdr);
    assert_eq!((video.width, video.height), size);
    video.evohevc = true;
    platform::normalize_video(&mut video);
    assert!(!video.evohevc);
}
