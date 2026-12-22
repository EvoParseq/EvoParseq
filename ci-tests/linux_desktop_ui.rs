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
