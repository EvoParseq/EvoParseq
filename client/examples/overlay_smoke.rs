//! Exercise the real two-window overlay on an isolated blank video HWND.
#[cfg(windows)]
mod windows_test {
    use evoparseq_client::{
        desktop,
        gui::{preview as ui, video_window::Window},
    };
    use iced::{window, Subscription, Task, Theme};
    use raw_window_handle::RawWindowHandle;
    use std::{
        path::PathBuf,
        sync::Arc,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{Foundation::*, UI::WindowsAndMessaging::*};
    #[derive(Clone, Debug)]
    enum Event {
        Ui(ui::Message),
        Tick,
        Bounds(bool, [i32; 4]),
    }
    struct Smoke {
        app: ui::App,
        video: Option<Arc<Window>>,
        directory: PathBuf,
        stage: u8,
        start: Instant,
        bar: Option<[i32; 4]>,
        panel: Option<[i32; 4]>,
        origin: Option<[i32; 4]>,
        panel_id: Option<window::Id>,
    }
    fn bounds(id: window::Id, panel: bool) -> Task<Event> {
        window::run(id, move |w| {
            let RawWindowHandle::Win32(raw) = w.window_handle().unwrap().as_raw() else {
                panic!("Windows handle required")
            };
            let mut r = RECT::default();
            assert_ne!(unsafe { GetWindowRect(raw.hwnd.get() as HWND, &mut r) }, 0);
            [r.left, r.top, r.right, r.bottom]
        })
        .map(move |r| Event::Bounds(panel, r))
    }
    impl Smoke {
        fn view(&self, id: window::Id) -> iced::Element<'_, Event> {
            ui::desktop_view(&self.app, id).map(Event::Ui)
        }
        fn update(&mut self, event: Event) -> Task<Event> {
            if self.start.elapsed() > Duration::from_secs(60) {
                if let Some(video) = &self.video {
                    video.close();
                }
                return iced::exit();
            }
            match event {
                Event::Bounds(panel, r) => {
                    if panel {
                        self.panel = Some(r)
                    } else {
                        self.bar = Some(r)
                    }
                }
                Event::Ui(message) => {
                    if matches!(message,ui::Message::Close(id) if id==self.app.main) {
                        if let Some(video) = &self.video {
                            video.close();
                        }
                        return iced::exit();
                    }
                    return self.app.update(message).map(Event::Ui);
                }
                Event::Tick => {
                    eprintln!("isolated overlay stage={}", self.stage);
                    match self.stage {
                        0 => {
                            eprintln!("isolated overlay stage=start");
                            let (app, video, task) =
                                ui::smoke_app(self.directory.clone(), self.app.main);
                            self.app = app;
                            self.video = Some(video);
                            unsafe {
                                if let Some(video) = &self.video {
                                    SetForegroundWindow(video.handle());
                                }
                            }
                            self.stage = 1;
                            return Task::batch([
                                window::minimize(self.app.main, true),
                                task.map(Event::Ui),
                            ]);
                        }
                        1 => {
                            self.stage = 2;
                            return self.app.update(ui::Message::Expand).map(Event::Ui);
                        }
                        2 => {
                            let (Some(bar), Some(panel)) = (self.app.overlay, self.app.flyout)
                            else {
                                return Task::none();
                            };
                            self.panel_id = Some(panel);
                            self.stage = 3;
                            return Task::batch([bounds(bar, false), bounds(panel, true)]);
                        }
                        3 => {
                            if std::env::args().any(|a| a == "--hold")
                                && self.start.elapsed() < Duration::from_secs(40)
                            {
                                return Task::none();
                            }
                            let (Some(bar), Some(panel)) = (self.bar, self.panel) else {
                                return Task::none();
                            };
                            assert_eq!(bar[2], panel[2]);
                            self.origin = Some(bar);
                            self.bar = None;
                            self.panel = None;
                            self.stage = 4;
                            return window::run(self.app.overlay.unwrap(), move |w| {
                                let RawWindowHandle::Win32(raw) =
                                    w.window_handle().unwrap().as_raw()
                                else {
                                    panic!("Windows handle required")
                                };
                                unsafe {
                                    SendMessageW(raw.hwnd.get() as HWND, WM_ENTERSIZEMOVE, 0, 0);
                                    SetWindowPos(
                                        raw.hwnd.get() as HWND,
                                        std::ptr::null_mut(),
                                        bar[0] + 40,
                                        bar[1] + 30,
                                        0,
                                        0,
                                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                                    );
                                    SendMessageW(raw.hwnd.get() as HWND, WM_EXITSIZEMOVE, 0, 0);
                                }
                            })
                            .map(|_| Event::Ui(ui::Message::Ignore));
                        }
                        4 => {
                            self.stage = 5;
                            return Task::batch([
                                bounds(self.app.overlay.unwrap(), false),
                                bounds(self.app.flyout.unwrap(), true),
                            ]);
                        }
                        5 => {
                            let (Some(bar), Some(panel)) = (self.bar, self.panel) else {
                                return Task::none();
                            };
                            let origin = self.origin.unwrap();
                            assert_eq!((bar[0], bar[1]), (origin[0] + 40, origin[1] + 30));
                            assert!((bar[2] - panel[2]).abs() <= 2);
                            let scale = (bar[2] - bar[0]) as f32 / desktop::OVERLAY_WIDTH;
                            assert!(
                                (panel[1]
                                    - bar[1]
                                    - ((desktop::OVERLAY_COLLAPSED + 8.) * scale).round() as i32)
                                    .abs()
                                    <= 2
                            );
                            self.stage = 6;
                            return self.app.update(ui::Message::Stats).map(Event::Ui);
                        }
                        6 => {
                            assert_eq!(self.app.flyout, self.panel_id);
                            self.stage = 7;
                            return self
                                .app
                                .update(ui::Message::Close(self.app.flyout.unwrap()))
                                .map(Event::Ui);
                        }
                        7 => {
                            assert!(self.app.flyout.is_none());
                            self.stage = 8;
                            return self.app.update(ui::Message::Expand).map(Event::Ui);
                        }
                        8 => {
                            assert!(self.app.flyout.is_some());
                            self.stage = 9;
                            return self
                                .app
                                .update(ui::Message::Appearance(desktop::Appearance::Light))
                                .map(Event::Ui);
                        }
                        9 => {
                            *self.app.active.as_ref().unwrap().result.lock().unwrap() =
                                Some(Ok(()));
                            self.stage = 10;
                            if let Some(video) = &self.video {
                                video.close();
                            }
                            return self.app.update(ui::Message::Tick).map(Event::Ui);
                        }
                        _ => {
                            assert!(self.app.active.is_none());
                            assert!(self.app.overlay.is_none());
                            assert!(self.app.flyout.is_none());
                            std::fs::write(self.directory.join("PASS.txt"),"Real Iced windows opened, moved together, switched panels, changed theme, closed and released. No network or media capture.").unwrap();
                            return iced::exit();
                        }
                    }
                }
            }
            Task::none()
        }
    }
    pub fn run() -> anyhow::Result<()> {
        ui::prepare_runtime();
        let directory = std::env::args_os()
            .nth(1)
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("Provide an isolated report directory"))?;
        std::fs::create_dir_all(&directory)?;
        let report = directory.clone();
        let _ = iced::daemon(
            move || {
                let (main, open) = window::open(window::Settings {
                    size: iced::Size::new(desktop::WIDTH, desktop::HEIGHT),
                    exit_on_close_request: false,
                    ..Default::default()
                });
                let app = ui::empty_smoke_app(directory.clone(), main);
                (
                    Smoke {
                        app,
                        video: None,
                        directory: directory.clone(),
                        stage: 0,
                        start: Instant::now(),
                        bar: None,
                        panel: None,
                        origin: None,
                        panel_id: None,
                    },
                    Task::batch([open.map(|id| Event::Ui(ui::Message::Opened(id)))]),
                )
            },
            Smoke::update,
            Smoke::view,
        )
        .default_font(iced::Font::with_name(desktop::FONT_FAMILY))
        .title(|s: &Smoke, id| {
            String::from(if s.app.overlay == Some(id) {
                "EvoParseq toolbar fixture"
            } else if s.app.flyout == Some(id) {
                "EvoParseq panel fixture"
            } else {
                "EvoParseq isolated overlay test"
            })
        })
        .subscription(|s: &Smoke| {
            Subscription::batch([
                ui::subscription(&s.app).map(Event::Ui),
                iced::time::every(Duration::from_secs(1)).map(|_| Event::Tick),
            ])
        })
        .theme(|s: &Smoke, _| {
            if s.app.book.appearance == desktop::Appearance::Dark {
                Theme::Dark
            } else {
                Theme::Light
            }
        })
        .style(|_: &Smoke, _| iced::theme::Style {
            background_color: iced::Color::TRANSPARENT,
            text_color: iced::Color::WHITE,
        })
        .run();
        anyhow::ensure!(
            report.join("PASS.txt").exists(),
            "Overlay lifecycle test did not complete"
        );
        Ok(())
    }
}
#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    windows_test::run()
}
#[cfg(not(windows))]
fn main() {
    eprintln!("This isolated overlay test requires Windows.");
}
