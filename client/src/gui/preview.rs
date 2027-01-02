//! Isolated GUI preview. No real profiles, secrets, network or video capture.
pub use super::app::{App, Message};
use super::{platform, style::Palette, video_window::Window, view};
use crate::{
    desktop::{Appearance, Page},
    model::{Book, Host},
};
use iced::{window, Subscription, Task, Theme};
use std::path::{Path, PathBuf};
#[derive(Clone, Debug)]
enum Event {
    Open(window::Id),
    Next,
    Shot(window::Screenshot),
    Ui(Message),
}
struct Preview {
    app: App,
    output: PathBuf,
    stage: usize,
    waiting: bool,
}
fn sample(directory: PathBuf, main: window::Id) -> App {
    let mut book = Book::default();
    for name in ["Studio PC", "Living room"] {
        book.add(
            Host::new(
                name,
                &evoparseq_core::secure::Identity::generate()
                    .public
                    .to_string(),
            )
            .unwrap(),
        )
        .unwrap();
    }
    let mut app = App::fixture(directory, book, main);
    app.edit.selected = Some(0);
    app
}
pub fn prepare_runtime() {
    platform::configure_renderer();
}
pub fn desktop_view(app: &App, id: window::Id) -> iced::Element<'_, Message> {
    view::view(app, id)
}
pub fn subscription(app: &App) -> Subscription<Message> {
    app.subscription()
}
pub fn empty_smoke_app(directory: PathBuf, id: window::Id) -> App {
    sample(directory, id)
}
pub fn smoke_app(
    directory: PathBuf,
    id: window::Id,
) -> (App, std::sync::Arc<Window>, Task<Message>) {
    let mut app = sample(directory, id);
    let window = Window::create_native().expect("isolated video window");
    *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
        permissions: [true; 3],
        ..Default::default()
    });
    let fixture = platform::Session::fixture(window.clone());
    let task = app.update(Message::Started(std::sync::Arc::new(
        std::sync::Mutex::new(Some(Ok(fixture))),
    )));
    (app, window, task)
}
pub fn run(directory: &Path) -> anyhow::Result<()> {
    platform::configure_renderer();
    std::fs::create_dir_all(directory)?;
    let directory = directory.to_path_buf();
    iced::daemon(
        move || {
            let (id, open) = window::open(window::Settings {
                size: iced::Size::new(crate::desktop::WIDTH, crate::desktop::HEIGHT),
                decorations: false,
                transparent: true,
                exit_on_close_request: false,
                ..Default::default()
            });
            (
                Preview {
                    app: sample(directory.clone(), id),
                    output: directory.clone(),
                    stage: 0,
                    waiting: false,
                },
                open.map(Event::Open),
            )
        },
        Preview::update,
        Preview::view,
    )
    .title(|_: &Preview, _| String::from("EvoParseq isolated GUI preview"))
    .subscription(|_| {
        Subscription::batch([
            iced::time::every(std::time::Duration::from_secs(2)).map(|_| Event::Next),
            window::close_requests().map(|_| Event::Ui(Message::Close(window::Id::unique()))),
        ])
    })
    .theme(|p: &Preview, _| {
        if p.app.book.appearance == Appearance::Dark {
            Theme::Dark
        } else {
            Theme::Light
        }
    })
    .style(|p: &Preview, _| iced::theme::Style {
        background_color: iced::Color::TRANSPARENT,
        text_color: Palette::new(p.app.book.appearance).fg,
    })
    .default_font(iced::Font::with_name(crate::desktop::FONT_FAMILY))
    .antialiasing(true)
    .run()?;
    Ok(())
}
impl Preview {
    fn view(&self, id: window::Id) -> iced::Element<'_, Event> {
        if self.app.overlay == Some(id) {
            view::overlay_preview(&self.app).map(Event::Ui)
        } else {
            view::view(&self.app, id).map(Event::Ui)
        }
    }

    fn update(&mut self, event: Event) -> Task<Event> {
        match event {
            Event::Open(id) => return self.app.update(Message::Opened(id)).map(Event::Ui),
            Event::Ui(message) => {
                if matches!(message, Message::Close(_)) {
                    return iced::exit();
                }
            }
            Event::Next if !self.waiting => {
                self.waiting = true;
                return window::screenshot(self.app.overlay.unwrap_or(self.app.main))
                    .map(Event::Shot);
            }
            Event::Next => {}
            Event::Shot(shot) => {
                let name = [
                    "dark-main",
                    "light-main",
                    "dark-settings",
                    "light-identity",
                    "dark-overlay",
                    "light-overlay",
                    "light-stats",
                    "dark-add",
                ][self.stage];
                write_bmp(&self.output.join(format!("{name}.bmp")), &shot)
                    .expect("write isolated screenshot");
                self.waiting = false;
                self.stage += 1;
                match self.stage {
                    1 => self.app.book.appearance = Appearance::Light,
                    2 => {
                        self.app.book.appearance = Appearance::Dark;
                        self.app.edit.page = Page::Settings;
                    }
                    3 => {
                        self.app.book.appearance = Appearance::Light;
                        self.app.edit.page = Page::Identity;
                    }
                    4 => {
                        let window = Window::create_native().expect("isolated video HWND");
                        unsafe {
                            windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                                window.handle(),
                                windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
                            );
                        }
                        *window.panel.stats.lock().unwrap() =
                            Some(evoparseq_core::control::Stats {
                                permissions: [true; 3],
                                ..Default::default()
                            });
                        self.app.active = Some(platform::Session::fixture(window));
                        self.app.expanded = true;
                        self.app.book.appearance = Appearance::Dark;
                        let (w, h) = (
                            crate::desktop::OVERLAY_WIDTH,
                            crate::desktop::OVERLAY_COLLAPSED + crate::desktop::OVERLAY_EXPANDED,
                        );
                        let (id, open) = window::open(window::Settings {
                            size: iced::Size::new(w, h),
                            decorations: false,
                            transparent: true,
                            exit_on_close_request: false,
                            ..Default::default()
                        });
                        self.app.overlay = Some(id);
                        return open.map(Event::Open);
                    }
                    5 => self.app.book.appearance = Appearance::Light,
                    6 => {
                        self.app.stats = true;
                        self.app.expanded = false;
                    }
                    7 => {
                        if let Some(active) = self.app.active.take() {
                            active.window.close();
                        }
                        self.app.edit.page = Page::Add;
                        self.app.book.appearance = Appearance::Dark;
                        return self
                            .app
                            .overlay
                            .take()
                            .map_or_else(Task::none, window::close);
                    }
                    _ => {
                        std::fs::write(
                            self.output.join("COMPLETE.txt"),
                            "8 isolated Iced screenshots captured",
                        )
                        .unwrap();
                        return iced::exit();
                    }
                }
            }
        }
        Task::none()
    }
}
fn write_bmp(path: &Path, shot: &window::Screenshot) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    let size = 54 + shot.rgba.len() as u32;
    file.write_all(b"BM")?;
    file.write_all(&size.to_le_bytes())?;
    file.write_all(&[0; 4])?;
    file.write_all(&54u32.to_le_bytes())?;
    file.write_all(&40u32.to_le_bytes())?;
    file.write_all(&(shot.size.width as i32).to_le_bytes())?;
    file.write_all(&(-(shot.size.height as i32)).to_le_bytes())?;
    file.write_all(&1u16.to_le_bytes())?;
    file.write_all(&32u16.to_le_bytes())?;
    file.write_all(&[0; 24])?;
    for rgba in shot.rgba.as_chunks::<4>().0 {
        file.write_all(&[rgba[2], rgba[1], rgba[0], 255])?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_writes_only_isolated_ui_frames_and_exits_after_all_states() {
        let directory = std::env::temp_dir().join(format!(
            "evo-iced-preview-test-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&directory).unwrap();
        let app = sample(directory.clone(), window::Id::unique());
        let mut preview = Preview {
            app,
            output: directory.clone(),
            stage: 0,
            waiting: false,
        };
        let _ = preview.update(Event::Open(window::Id::unique()));
        let _ = preview.update(Event::Next);
        assert!(preview.waiting);
        let _ = preview.update(Event::Next);
        let shot = window::Screenshot::new(vec![100; 16], iced::Size::new(2, 2), 1.);
        for _ in 0..8 {
            let _ = preview.update(Event::Shot(shot.clone()));
        }
        assert!(directory.join("COMPLETE.txt").exists());
        assert_eq!(
            &std::fs::read(directory.join("dark-main.bmp")).unwrap()[..2],
            b"BM"
        );
        let _ = preview.update(Event::Ui(Message::Ignore));
        let _ = preview.update(Event::Ui(Message::Close(window::Id::unique())));
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn both_themes_all_pages_and_overlay_views_construct_without_profiles() {
        let directory = std::env::temp_dir().join(format!(
            "evo-iced-test-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&directory).unwrap();
        let mut app = sample(directory.clone(), window::Id::unique());
        for theme in Appearance::ALL {
            app.book.appearance = theme;
            for page in [
                Page::Hosts,
                Page::Settings,
                Page::Identity,
                Page::Add,
                Page::Details,
            ] {
                app.edit.page = page;
                let _ = view::view(&app, app.main);
            }
            let p = Palette::new(theme);
            let _ = p.card();
            let _ = p.glass();
            let _ = p.sidebar();
            let palette = Palette::for_theme(if theme == Appearance::Dark {
                &Theme::Dark
            } else {
                &Theme::Light
            });
            for status in [
                iced::widget::text_input::Status::Active,
                iced::widget::text_input::Status::Hovered,
                iced::widget::text_input::Status::Focused { is_hovered: false },
                iced::widget::text_input::Status::Disabled,
            ] {
                let style = palette.input(status);
                assert_eq!(style.border.radius.top_left, 12.);
                if let iced::Background::Color(bg) = style.background {
                    assert_ne!(style.value, bg);
                }
            }
            for status in [
                iced::widget::pick_list::Status::Active,
                iced::widget::pick_list::Status::Hovered,
                iced::widget::pick_list::Status::Opened { is_hovered: false },
            ] {
                let _ = palette.pick(status);
            }
            let _ = palette.menu();
            let scroll = palette.scroll(
                &Theme::Dark,
                iced::widget::scrollable::Status::Active {
                    is_horizontal_scrollbar_disabled: true,
                    is_vertical_scrollbar_disabled: false,
                },
            );
            assert_eq!(scroll.vertical_rail.scroller.border.radius.top_left, 8.);
            assert!(palette.line.a >= 0.3 || theme == Appearance::Dark);
            assert!(palette.line != iced::Color::WHITE);
            for status in [
                iced::widget::button::Status::Active,
                iced::widget::button::Status::Hovered,
                iced::widget::button::Status::Pressed,
                iced::widget::button::Status::Disabled,
            ] {
                let _ = p.button(true, false)(&Theme::Dark, status);
                let _ = p.button(false, true)(&Theme::Dark, status);
            }
        }
        app.book.hosts.clear();
        let _ = view::view(&app, app.main);
        app = sample(directory.clone(), app.main);
        for message in [
            Message::Name("Work".into()),
            Message::Key(nostr::prelude::Keys::generate().public_key().to_hex()),
            Message::Add,
            Message::Select(0),
            Message::CopyHost,
            Message::CopyKey,
            Message::Navigate(Page::Identity),
            Message::Appearance(Appearance::Light),
        ] {
            let _ = app.update(message);
        }
        assert_eq!(app.book.hosts.len(), 3);
        assert_eq!(
            Book::load(&app.path_for_test()).unwrap().appearance,
            Appearance::Light
        );
        let _ = app.update(Message::Resolution(0, "1280 × 720".into()));
        let _ = app.update(Message::Fps("30".into()));
        let _ = app.update(Message::Bitrate("10".into()));
        let _ = app.update(Message::Save);
        assert_eq!(app.book.video.width, 1280);
        let _ = app.update(Message::Remove);
        assert_eq!(app.book.hosts.len(), 2);
        let _ = app.update(Message::Connect);
        assert!(app.edit.error.is_some());
        let _ = view::view(&app, app.main);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
