//! Native Wayland video window. Iced owns the desktop and all controls.
#[path = "wayland_hdr.rs"]
pub(crate) mod hdr;
use crate::gui::platform::Window;
use anyhow::{Result, ensure};
use evoparseq_core::control::{ABSOLUTE, RELATIVE};
use raw_window_handle::*;
use std::{
    ptr::NonNull,
    sync::{Arc, atomic::Ordering},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
    },
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::wp::{
    content_type::v1::client::{
        wp_content_type_manager_v1 as content_manager, wp_content_type_v1 as content,
    },
    idle_inhibit::zv1::client::{
        zwp_idle_inhibit_manager_v1 as idle_manager, zwp_idle_inhibitor_v1 as inhibitor,
    },
    pointer_constraints::zv1::client::{
        zwp_confined_pointer_v1 as confined, zwp_locked_pointer_v1 as locked,
        zwp_pointer_constraints_v1 as constraints,
    },
    presentation_time::client::{wp_presentation, wp_presentation_feedback as feedback},
    relative_pointer::zv1::client::{
        zwp_relative_pointer_manager_v1 as relative_manager, zwp_relative_pointer_v1 as relative,
    },
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
pub struct Handles {
    surface: wl_surface::WlSurface,
    connection: Connection,
}
impl HasDisplayHandle for Handles {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        let display = NonNull::new(self.connection.backend().display_ptr().cast())
            .ok_or(HandleError::Unavailable)?;
        // SAFETY: the handle borrows our owned Wayland connection.
        Ok(unsafe {
            DisplayHandle::borrow_raw(RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
                display,
            )))
        })
    }
}
impl HasWindowHandle for Handles {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let surface =
            NonNull::new(self.surface.id().as_ptr().cast()).ok_or(HandleError::Unavailable)?;
        // SAFETY: wgpu retains Handles and its live connection until surface teardown.
        Ok(unsafe {
            WindowHandle::borrow_raw(RawWindowHandle::Wayland(WaylandWindowHandle::new(surface)))
        })
    }
}
pub(crate) struct Parent {
    connection: Connection,
    surface: wl_surface::WlSurface,
}
impl Parent {
    pub(crate) fn from_window(
        w: &(impl HasWindowHandle + HasDisplayHandle + ?Sized),
    ) -> Result<Self> {
        let (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(s)) =
            (w.display_handle()?.as_raw(), w.window_handle()?.as_raw())
        else {
            anyhow::bail!("A Wayland stream window is required")
        };
        // SAFETY: Iced owns the display and surface. The UI defers closing the
        // stream window until Session::finished joins the video owner.
        let backend = unsafe {
            wayland_backend::client::Backend::from_foreign_display(d.display.as_ptr().cast())
        };
        let connection = Connection::from_backend(backend);
        // SAFETY: the matched Wayland handle is a live wl_surface on this display.
        let id = unsafe {
            wayland_client::backend::ObjectId::from_ptr(
                wl_surface::WlSurface::interface(),
                s.surface.as_ptr().cast(),
            )
        }?;
        let surface = wl_surface::WlSurface::from_id(&connection, id)?;
        Ok(Self {
            connection,
            surface,
        })
    }
}
type OriginalGeometry = ((u32, u32), [i32; 4], i32);
pub struct Native {
    original: Option<OriginalGeometry>,
    pub connection: Connection,
    pub handles: Arc<Handles>,
    pub source: (u32, u32),
    pub size: (u32, u32),
    shortcuts: Option<crate::wayland_keys::Shortcuts>,
    queue: EventQueue<State>,
    presentation: Option<wp_presentation::WpPresentation>,
    game_hint: Option<content::WpContentTypeV1>,
    idle: Option<idle_manager::ZwpIdleInhibitManagerV1>,
    inhibitor: Option<inhibitor::ZwpIdleInhibitorV1>,
    state: State,
    fullscreen: bool,
    top: Option<xdg_toplevel::XdgToplevel>,
    child: Option<wl_subsurface::WlSubsurface>,
    viewport: Option<wp_viewport::WpViewport>,
}
// Protocol metadata only. Never wait for replies or keep a frame alive.
#[derive(Default)]
struct Outcome {
    timed: u64,
    calls: u64,
    discarded: u64,
    gaps: u64,
    slow: u64,
    slow_gaps: u64,
    slow_discarded: u64,
    total_us: u64,
    peak_us: u64,
}
impl Outcome {
    fn record(&mut self, us: Option<u64>, discard: bool, gap: bool) {
        self.calls += 1;
        self.discarded += u64::from(discard);
        self.gaps += u64::from(gap);
        let Some(us) = us else {
            return;
        };
        self.timed += 1;
        self.total_us = self.total_us.saturating_add(us);
        self.peak_us = self.peak_us.max(us);

        if us >= 8000 {
            self.slow += 1;
            self.slow_gaps += u64::from(gap);
            self.slow_discarded += u64::from(discard);
        }
    }
    fn report(&self) -> serde_json::Value {
        serde_json::json!({"calls":self.calls,"timed":self.timed,"average_us":(self.timed>0).then(||self.total_us as f64/self.timed as f64),"discarded":self.discarded,"visible_gaps":self.gaps,"slow_8ms":self.slow,"slow_gaps":self.slow_gaps,"slow_discarded":self.slow_discarded,"total_us":self.total_us,"peak_us":self.peak_us})
    }
}
type CommitTiming = (usize, u64, Option<usize>);
#[derive(Default)]
struct Feedback {
    outcomes: [Outcome; 9],
    // (commit serial, previous sampled serial), no image references.
    outstanding: [Option<(u64, u64, Option<CommitTiming>)>; 4],
    at_fifo: [Outcome; 3],
    last_requested: u64,
    coverage_breaks: u64,
    reordered: u64,
    submitted: u64,
    unsampled: u64,
    presented: u64,
    discarded: u64,
    last: Option<(u64, u64)>,
    consecutive: u64,
    gaps: u64,
    refresh_ns: Option<u32>,
    visible_intervals: u64,
    visible_gaps: u64,
    peak_ns: u64,
    window_peak_ns: u64,
    newest_reply: u64,
}
impl Feedback {
    fn pending(&self) -> usize {
        self.outstanding.iter().flatten().count()
    }
    fn request(&mut self) -> Option<u64> {
        self.submitted += 1;
        let Some(slot) = self.outstanding.iter_mut().find(|s| s.is_none()) else {
            self.unsampled += 1;
            return None;
        };
        *slot = Some((self.submitted, self.last_requested, None));
        self.last_requested = self.submitted;
        Some(self.submitted)
    }
    fn annotate(
        &mut self,
        serial: u64,
        elapsed: std::time::Duration,
        state: Option<crate::video_vulkan::Completion>,
        slow_trigger: bool,
        entry: Option<crate::video_vulkan::Completion>,
    ) {
        use crate::video_vulkan::Completion::*;
        if let Some((_, _, trace)) = self
            .outstanding
            .iter_mut()
            .flatten()
            .find(|x| x.0 == serial)
        {
            let bucket = match state {
                Some(Rendered) => 0,
                Some(RenderPending) => 1,
                Some(DecodePending) => 2,
                None => 3,
            };
            *trace = Some((
                bucket + if slow_trigger { 4 } else { 0 },
                elapsed.as_micros() as u64,
                entry.map(|state| state as usize),
            ));
        }
    }
    fn complete(&mut self, serial: u64, time: Option<(u64, u32)>) {
        let Some((_, previous, trace)) = self
            .outstanding
            .iter_mut()
            .find_map(|s| s.take_if(|(id, _, _)| *id == serial))
        else {
            return;
        };
        {
            let (bucket, us) = trace.map_or((8, None), |(index, time, _)| (index, Some(time)));
            let gap = serial == previous + 1
                && previous == self.newest_reply
                && serial > self.newest_reply
                && self
                    .last
                    .zip(time)
                    .is_some_and(|((_, last), (now, _))| now.saturating_sub(last) >= 25_000_000);
            self.outcomes[bucket].record(us, time.is_none(), gap);
            if let Some((_, _, Some(index))) = trace {
                self.at_fifo[index].record(us, time.is_none(), gap);
            }
        }
        if time.is_some() {
            self.presented += 1;
        } else {
            self.discarded += 1;
        }
        // Never bridge an unsampled surface commit: it may have been
        // visible. Distinguish that uncertainty from out-of-order replies.
        // Count sampling breaks independently of delivery order. Count
        // each late reply once, not both sides of the discontinuity.
        if serial != previous + 1 {
            self.coverage_breaks += 1;
            self.last = None;
        }
        if serial <= self.newest_reply {
            self.reordered += 1;
            self.last = None;
            return;
        }
        if previous != self.newest_reply {
            self.last = None;
        }
        self.newest_reply = serial;
        let Some((ns, refresh)) = time else { return };
        self.refresh_ns = (refresh != 0).then_some(refresh);
        if let Some((prev, last)) = self.last.replace((serial, ns))
            && ns > last
        {
            let interval = ns - last;
            let gap = u64::from(interval >= 25_000_000);
            self.visible_intervals += 1;
            self.visible_gaps += gap;
            self.peak_ns = self.peak_ns.max(interval);
            self.window_peak_ns = self.window_peak_ns.max(interval);
            if serial == prev + 1 {
                self.consecutive += 1;
                self.gaps += gap;
            }
        }
    }
}
#[test]
fn feedback_pairs_completion_only_with_matching_commits() {
    use crate::video_vulkan::Completion::*;
    let mut f = Feedback::default();
    for state in [
        Some(Rendered),
        Some(RenderPending),
        Some(DecodePending),
        None,
    ] {
        let id = f.request().unwrap();
        f.annotate(
            id,
            std::time::Duration::from_millis(9),
            state,
            false,
            Some(RenderPending),
        );
    }
    assert!(f.request().is_none());
    f.annotate(5, std::time::Duration::ZERO, None, false, None);
    f.complete(1, Some((1, 0)));
    f.complete(2, None);
    f.complete(3, Some((33_000_001, 0)));
    f.complete(4, Some((49_000_001, 0)));
    f.complete(4, None);
    assert_eq!(f.outcomes[0].report()["peak_us"], 9000);
    assert_eq!(f.outcomes[1].slow_discarded, 1);
    assert_eq!(f.outcomes[2].slow_gaps, 1);
    assert!(f.at_fifo[1].slow_gaps >= 1);
    assert_eq!(f.outcomes[3].calls, 1);
    assert_eq!(f.outcomes[3].gaps, 0);
    let id = f.request().unwrap();
    f.complete(id, None);
    assert_eq!(f.outcomes[8].calls, 1);
    assert_eq!(f.outcomes[3].timed, 1);
    assert_eq!(f.outcomes[8].discarded, 1);
    assert!(f.outcomes[8].report()["average_us"].is_null());
    let id = f.request().unwrap();
    f.annotate(
        id,
        std::time::Duration::from_millis(10),
        Some(Rendered),
        true,
        None,
    );
    f.complete(id, None);
    assert_eq!(f.outcomes[4].report()["average_us"], 10000.);
}

#[test]
fn feedback_does_not_count_unsampled_commits_as_stalls() {
    let mut f = Feedback::default();
    for serial in 1..=4 {
        assert_eq!(f.request(), Some(serial));
    }
    assert_eq!(f.request(), None);
    f.complete(1, Some((1_000_000, 16_666_667)));
    f.complete(1, None);
    f.complete(99, None);
    assert_eq!(f.pending(), 3);
    f.complete(2, Some((17_000_000, 16_666_667)));
    f.complete(3, None);
    f.complete(4, Some((50_000_000, 16_666_667)));
    assert_eq!(f.request(), Some(6));
    f.complete(6, Some((150_000_000, 0)));
    assert_eq!(f.request(), Some(7));
    f.complete(7, Some((175_000_000, 0)));
    assert_eq!(
        (f.presented, f.discarded, f.consecutive, f.gaps),
        (5, 1, 2, 1)
    );
    assert_eq!(
        (f.visible_intervals, f.visible_gaps, f.peak_ns),
        (3, 2, 33_000_000)
    );
    assert_eq!(f.window_peak_ns, 33_000_000);
    assert_eq!((f.pending(), f.unsampled, f.refresh_ns), (0, 1, None));
    assert_eq!(f.request(), Some(8));
    assert_eq!(f.request(), Some(9));
    f.complete(9, Some((300_000_000, 0)));
    f.complete(8, Some((200_000_000, 0)));
    f.complete(8, None);
    assert_eq!((f.visible_intervals, f.pending()), (3, 0));
    assert_eq!((f.coverage_breaks, f.reordered, f.discarded), (1, 1, 1));
}
#[test]
fn feedback_late_visible_reply_and_unsampled_commit_break_coverage_independently() {
    let mut f = Feedback::default();
    for serial in 1..=4 {
        assert_eq!(f.request(), Some(serial));
    }
    assert_eq!(f.request(), None);
    for serial in 1..=3 {
        f.complete(serial, Some((serial * 16_000_000, 0)));
    }
    assert_eq!(f.request(), Some(6));
    f.complete(6, Some((96_000_000, 0)));
    f.complete(4, Some((97_000_000, 0)));
    assert_eq!(f.request(), Some(7));
    f.complete(7, Some((130_000_000, 0)));
    assert_eq!((f.coverage_breaks, f.reordered), (1, 1));
    assert_eq!((f.visible_intervals, f.visible_gaps), (2, 0));
    assert_eq!(f.pending(), 0);
}
#[path = "wayland/pointer.rs"]
mod pointer;
struct State {
    cursor: pointer::Cursor,
    feedback: Feedback,
    target: wl_surface::WlSurface,
    layout: Option<crate::stream_layout::Layout>,
    pointer_inside: bool,
    local: bool,
    position: Option<(f64, f64)>,
    window: Arc<Window>,
    size: (u32, u32),
    source: (u32, u32),
    configured: bool,
    focused: bool,
    relative_pointer: Option<relative::ZwpRelativePointerV1>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    relative: Option<relative_manager::ZwpRelativePointerManagerV1>,
    constraints: Option<constraints::ZwpPointerConstraintsV1>,
    confinement: Option<confined::ZwpConfinedPointerV1>,
    lock: Option<locked::ZwpLockedPointerV1>,
    locked: bool,
    remainder: [f64; 2],
}
impl Native {
    pub fn new(window: Arc<Window>, source: (u32, u32), parent: Option<Parent>) -> Result<Self> {
        let connection = match &parent {
            Some(p) => p.connection.clone(),
            None => Connection::connect_to_env()?,
        };
        let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
        let q = &queue.handle();
        let compositor: wl_compositor::WlCompositor = globals.bind(q, 1..=4, ())?;
        let surface = compositor.create_surface(q, ());
        let (target, child, top, layout) = if let Some(parent) = parent {
            let layout = *window.layout.lock().unwrap();
            let sub: wl_subcompositor::WlSubcompositor = globals.bind(q, 1..=1, ())?;
            let role = sub.get_subsurface(&surface, &parent.surface, q, ());
            sub.destroy();
            let empty = compositor.create_region(q, ());
            surface.set_input_region(Some(&empty));
            empty.destroy();
            role.set_desync();
            role.place_below(&parent.surface);
            role.set_position(0, layout.caption() as i32);
            parent.surface.commit();
            (parent.surface, Some(role), None, Some(layout))
        } else {
            // The isolated Mutter fixture supplies its own top-level.
            let wm: xdg_wm_base::XdgWmBase = globals.bind(q, 1..=3, ())?;
            let shell = wm.get_xdg_surface(&surface, q, ());
            let top = shell.get_toplevel(q, ());
            (surface.clone(), None, Some(top), None)
        };
        // Keep a surface-local destination while Vulkan replaces its swapchain.
        // This also resizes the last committed buffer when the host is idle.
        let viewport = layout.and_then(|l| {
            let manager: wp_viewporter::WpViewporter = globals.bind(q, 1..=1, ()).ok()?;
            let viewport = manager.get_viewport(&surface, q, ());
            manager.destroy();
            let (w, h) = l.video_size();
            viewport.set_destination(w as i32, h as i32);
            Some(viewport)
        });
        let presentation = globals.bind(q, 1..=1, ()).ok();
        // The compositor owns adaptive sync. Mark only our video surface as
        // latency-sensitive, never the Iced parent or its controls. This also
        // covers direct DMA-BUF commits without changing the swapchain.
        let game_hint = if window.vrr {
            globals
                .bind::<content_manager::WpContentTypeManagerV1, _, _>(q, 1..=1, ())
                .ok()
                .map(|manager| {
                    let hint = manager.get_surface_content_type(&surface, q, ());
                    manager.destroy();
                    hint.set_content_type(content::Type::Game);
                    hint
                })
        } else {
            None
        };
        let idle = globals.bind(q, 1..=1, ()).ok();
        let mut state = State {
            cursor: pointer::Cursor::new(
                &connection,
                &compositor,
                globals.bind(q, 1..=1, ()).ok(),
                q,
            ),
            feedback: Default::default(),
            target,
            layout,
            pointer_inside: layout.is_none(),
            local: false,
            position: None,
            window,
            size: layout.map_or((source.0.min(1280), source.1.min(720)), |l| l.video_size()),
            source,
            configured: layout.is_some(),
            focused: false,
            pointer: None,
            relative_pointer: None,
            keyboard: None,
            relative: globals.bind(q, 1..=1, ()).ok(),
            constraints: globals.bind(q, 1..=1, ()).ok(),
            confinement: None,
            lock: None,
            locked: false,
            remainder: [0.; 2],
        };
        let _: wl_seat::WlSeat = globals.bind(q, 5..=7, ())?;
        surface.commit();
        queue.roundtrip(&mut state)?;
        ensure!(
            state.configured,
            "Wayland did not configure the video window"
        );
        let handles = Arc::new(Handles {
            surface,
            connection: connection.clone(),
        });
        let shortcuts =
            crate::wayland_keys::Shortcuts::new(connection.clone(), state.target.clone()).ok();
        if state.window.index == 0 {
            crate::clipboard::attach(&state.window, &connection);
        }
        Ok(Self {
            original: None,
            presentation,
            game_hint,
            idle,
            inhibitor: None,
            shortcuts,
            connection,
            handles,
            source,
            size: state.size,
            queue,
            state,
            top,
            child,
            viewport,
            fullscreen: layout.is_some_and(|l| l.fullscreen),
        })
    }
    pub(super) fn before_present(&mut self, diagnostics: bool) -> Option<u64> {
        if let Some(presentation) = &self.presentation
            && diagnostics
            && let Some(serial) = self.state.feedback.request()
        {
            presentation.feedback(&self.handles.surface, &self.queue.handle(), serial);
            return Some(serial);
        }
        None
    }
    pub(super) fn annotate_present(
        &mut self,
        serial: u64,
        trace: crate::video_vulkan::PresentTrace,
    ) {
        let f = &mut self.state.feedback;
        f.annotate(
            serial,
            trace.returned.duration_since(trace.present),
            trace.completion,
            trace.slow_trigger,
            trace.before_fifo,
        );
    }
    pub(super) fn sample(&mut self) -> serde_json::Value {
        let window_peak = std::mem::take(&mut self.state.feedback.window_peak_ns);
        let f = &self.state.feedback;
        serde_json::json!({"idle_supported":self.idle.is_some(),"idle_requested":self.inhibitor.is_some(),
        "game_hint_sent":self.game_hint.is_some(),"fullscreen_requested":self.fullscreen,
        "feedback":self.presentation.as_ref().map(|_|serde_json::json!({
           "slow_trigger_only":{"rendered":f.outcomes[4].report(),"render_pending":f.outcomes[5].report(),"decode_pending":f.outcomes[6].report(),"unmeasured":f.outcomes[7].report()},
           "untraced":f.outcomes[8].report(),
           "at_fifo_entry":{"rendered":f.at_fifo[0].report(),"render_pending":f.at_fifo[1].report(),"decode_pending":f.at_fifo[2].report()},
           "at_present_return":{"rendered":f.outcomes[0].report(),"render_pending":f.outcomes[1].report(),"decode_pending":f.outcomes[2].report(),"unmeasured":f.outcomes[3].report()},
           "submitted":f.submitted,"presented":f.presented,"discarded":f.discarded,
           "pending":f.pending(),"coverage_breaks":f.coverage_breaks,"reordered":f.reordered,"unsampled":f.unsampled,"visible_intervals":f.visible_intervals,
           "window_peak_ns":(window_peak>0).then_some(window_peak),"visible_gaps_25ms":f.visible_gaps,"visible_peak_ns":f.peak_ns,
           "consecutive":f.consecutive,"gaps_25ms":f.gaps,"refresh_ns":f.refresh_ns
        }))})
    }
    fn set_idle_inhibit(&mut self, enabled: bool) {
        if !enabled {
            if let Some(object) = self.inhibitor.take() {
                object.destroy();
            }
        } else if self.inhibitor.is_none()
            && let Some(manager) = &self.idle
        {
            // Inhibit the focused toplevel. The Vulkan subsurface has no
            // input region and can be recreated independently of focus.
            self.inhibitor =
                Some(manager.create_inhibitor(&self.state.target, &self.queue.handle(), ()));
        }
    }
    pub(super) fn can_attach(&self) -> bool {
        self.child.is_some() && self.viewport.is_some()
    }
    fn update_original(&mut self, source: (u32, u32)) -> Result<bool> {
        let layout = self
            .state
            .layout
            .ok_or_else(|| anyhow::anyhow!("missing video layout"))?;
        let [l, t, r, b] = (crate::viewport::Viewport {
            source,
            client: layout.video_size(),
        })
        .rect()
        .ok_or_else(|| anyhow::anyhow!("empty display"))?;
        let geometry = (source, [l, t, r, b], layout.caption() as i32);
        if self.original != Some(geometry) {
            let viewport = self.viewport.as_ref().unwrap();
            viewport.set_source(0., 0., source.0 as f64, source.1 as f64);
            viewport.set_destination(r - l, b - t);
            self.child.as_ref().unwrap().set_position(l, t + geometry.2);
            self.state.target.commit();
            self.original = Some(geometry);
            return Ok(true);
        }
        Ok(false)
    }
    pub(super) fn attach_original(&mut self, buffer: &wl_buffer::WlBuffer) -> Result<()> {
        self.update_original(self.source)?;
        let _ = self.before_present(crate::event_log::enabled());
        let surface = &self.handles.surface;
        surface.attach(Some(buffer), 0, 0);
        surface.damage(0, 0, i32::MAX, i32::MAX);
        surface.commit();

        Ok(())
    }
    pub(super) fn restore_rendering(&mut self) {
        if self.original.is_some()
            && let Some(layout) = self.state.layout
        {
            let vp = self.viewport.as_ref().unwrap();
            vp.set_source(-1., -1., -1., -1.);
            let (w, h) = layout.video_size();
            vp.set_destination(w as i32, h as i32);
            self.child
                .as_ref()
                .unwrap()
                .set_position(0, layout.caption() as i32);
            self.state.target.commit();
            self.original = None;
        }
    }
    pub fn buffer_size(&self) -> (u32, u32) {
        if self.viewport.is_some()
            && let Some(l) = self.state.layout
        {
            l.buffer_size()
        } else {
            self.size
        }
    }
    pub fn dispatch(&mut self) -> Result<()> {
        self.state.source = self.source;
        if self.child.is_some() {
            let l = *self.state.window.layout.lock().unwrap();
            self.state.layout = Some(l);
            let size = l.video_size();
            // Resize the attached buffer even if a static desktop sends no new frame.
            if let Some((source, ..)) = self.original
                && (self.state.size != size || self.fullscreen != l.fullscreen)
                && self.update_original(source)?
            {
                self.handles.surface.commit();
            }
            if self.state.size != size && self.original.is_none() {
                if let Some(viewport) = &self.viewport {
                    viewport.set_destination(size.0 as i32, size.1 as i32);
                    self.handles.surface.commit();
                }
            }
            self.state.size = size;
            if self.fullscreen != l.fullscreen
                && self.original.is_none()
                && let Some(child) = &self.child
            {
                child.set_position(0, l.caption() as i32);
                self.state.target.commit();
            }
            self.fullscreen = l.fullscreen;
        }
        self.queue.dispatch_pending(&mut self.state)?;
        self.state
            .window
            .focused
            .store(self.state.focused, Ordering::Release);
        self.size = self.state.size;
        self.set_idle_inhibit(self.state.focused && self.state.window.ready());
        let window = &self.state.window;
        if let Some(shortcuts) = self.shortcuts.as_mut() {
            shortcuts.update(
                self.state.focused
                    && !window.panel.input_denied()
                    && window.controls().capture.keyboard(),
            );
        }
        let fullscreen = window.fullscreen_requested.load(Ordering::Acquire);
        if fullscreen != self.fullscreen
            && let Some(top) = &self.top
        {
            if fullscreen {
                top.set_fullscreen(None)
            } else {
                top.unset_fullscreen()
            }
            self.fullscreen = fullscreen;
        }
        if self.state.focused
            && self.state.constraints.is_some()
            && self.state.relative_pointer.is_some()
        {
            // Capture is reconciled just below on every dispatch, including mode changes.
            crate::session_controls::follow_host_input(&window.panel, &window.automatic_input);
        }
        let want = self.state.focused && window.panel.state().input == RELATIVE;
        let confine = self.state.focused
            && window.count() == 1
            && window.controls().capture.mouse()
            && window.panel.state().input == ABSOLUTE;
        if !confine && let Some(bound) = self.state.confinement.take() {
            bound.destroy();
        }
        if want && self.state.lock.is_none() {
            if let (Some(manager), Some(pointer), Some(_)) = (
                &self.state.constraints,
                &self.state.pointer,
                &self.state.relative,
            ) {
                self.state.lock = Some(manager.lock_pointer(
                    &self.state.target,
                    pointer,
                    None,
                    constraints::Lifetime::Persistent,
                    &self.queue.handle(),
                    (),
                ));
            } else if self.state.pointer.is_some() {
                anyhow::bail!(
                    "Relative mouse mode requires Wayland pointer constraints and relative pointer support."
                );
            }
        } else if !want && let Some(lock) = self.state.lock.take() {
            lock.destroy();
            self.state.locked = false;
            self.state.remainder = [0.; 2];
        }
        if confine
            && self.state.confinement.is_none()
            && let (Some(manager), Some(pointer)) = (&self.state.constraints, &self.state.pointer)
        {
            self.state.confinement = Some(manager.confine_pointer(
                &self.state.target,
                pointer,
                None,
                constraints::Lifetime::Persistent,
                &self.queue.handle(),
                (),
            ));
        }
        self.state.cursor.update(&self.state, &self.queue.handle());
        self.connection.flush()?;
        Ok(())
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        self.set_idle_inhibit(false);
        if let Some(manager) = self.idle.take() {
            manager.destroy();
        }
        if let Some(p) = self.presentation.take() {
            p.destroy();
        }
        if let Some(hint) = self.game_hint.take() {
            hint.destroy();
        }
        if let Some(child) = self.child.take() {
            self.shortcuts.take();
            if let Some(lock) = self.state.lock.take() {
                lock.destroy();
            }
            if let Some(bound) = self.state.confinement.take() {
                bound.destroy();
            }
            if let Some(relative) = self.state.relative_pointer.take() {
                relative.destroy();
            }
            if let Some(pointer) = self.state.pointer.take() {
                pointer.release();
            }
            if let Some(keyboard) = self.state.keyboard.take() {
                keyboard.release();
            }
            if let Some(viewport) = self.viewport.take() {
                viewport.destroy();
            }
            child.destroy();
            self.handles.surface.destroy();
            let _ = self.connection.flush();
        }
    }
}
delegate_noop!(State:ignore wl_shm::WlShm);
delegate_noop!(State:ignore wl_shm_pool::WlShmPool);
delegate_noop!(State:ignore wl_buffer::WlBuffer);
delegate_noop!(State:ignore wp_viewporter::WpViewporter);
delegate_noop!(State:ignore wp_viewport::WpViewport);
delegate_noop!(State:ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(State:ignore wl_subsurface::WlSubsurface);
delegate_noop!(State:ignore wl_region::WlRegion);
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
// Persistent confinement can reactivate after Unconfined. Release the object
// only on a policy/focus change or seat loss, never duplicate the constraint.
delegate_noop!(State:ignore confined::ZwpConfinedPointerV1);
delegate_noop!(State:ignore wl_compositor::WlCompositor);
delegate_noop!(State:ignore wl_surface::WlSurface);
delegate_noop!(State:ignore relative_manager::ZwpRelativePointerManagerV1);
delegate_noop!(State:ignore constraints::ZwpPointerConstraintsV1);
macro_rules! events {
    ($module:ident,$object:ident, |$s:ident,$obj:ident,$event:ident,$q:ident| $body:block)=>{
        impl Dispatch<$module::$object,()> for State{
            fn event($s:&mut Self,$obj:&$module::$object,$event:$module::Event,_:&(),_:&Connection,$q:&QueueHandle<Self>) $body
        }
    };
}
delegate_noop!(State:ignore idle_manager::ZwpIdleInhibitManagerV1);
delegate_noop!(State:ignore inhibitor::ZwpIdleInhibitorV1);
delegate_noop!(State:ignore wp_presentation::WpPresentation);
delegate_noop!(State:ignore content_manager::WpContentTypeManagerV1);
delegate_noop!(State:ignore content::WpContentTypeV1);
impl Dispatch<feedback::WpPresentationFeedback, u64> for State {
    fn event(
        s: &mut Self,
        _: &feedback::WpPresentationFeedback,
        event: feedback::Event,
        serial: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                ..
            } => {
                // Presentation timestamps share a compositor clock, not necessarily
                // Rust's clock. Only subtract consecutive feedback timestamps.
                let sec = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                let ns = sec
                    .saturating_mul(1_000_000_000)
                    .saturating_add(u64::from(tv_nsec));
                s.feedback.complete(*serial, Some((ns, refresh)));
            }
            feedback::Event::Discarded => s.feedback.complete(*serial, None),
            _ => {}
        }
    }
}
events!(xdg_wm_base, XdgWmBase, |_s, wm, event, _q| {
    if let xdg_wm_base::Event::Ping { serial } = event {
        wm.pong(serial);
    }
});
events!(xdg_surface, XdgSurface, |s, surface, event, _q| {
    if let xdg_surface::Event::Configure { serial } = event {
        surface.ack_configure(serial);
        s.configured = true;
    }
});
events!(xdg_toplevel, XdgToplevel, |s, _top, event, _q| {
    match event {
        xdg_toplevel::Event::Close => s.window.request_stop(),
        xdg_toplevel::Event::Configure { width, height, .. } if width > 0 && height > 0 => {
            s.size = (width as u32, height as u32)
        }
        _ => {}
    }
});
events!(wl_seat, WlSeat, |s, seat, event, q| {
    if let wl_seat::Event::Capabilities {
        capabilities: WEnum::Value(caps),
    } = event
    {
        if caps.contains(wl_seat::Capability::Keyboard) {
            s.keyboard.get_or_insert_with(|| seat.get_keyboard(q, ()));
        } else if let Some(keyboard) = s.keyboard.take() {
            keyboard.release();
            s.window.panel.clipboard_window(0);
            s.focused = false;
            s.window.panel.release();
        }
        if caps.contains(wl_seat::Capability::Pointer) {
            if s.pointer.is_none() {
                let pointer = seat.get_pointer(q, ());
                if let Some(manager) = &s.relative {
                    s.relative_pointer = Some(manager.get_relative_pointer(&pointer, q, ()));
                }
                s.pointer = Some(pointer);
            }
        } else if let Some(pointer) = s.pointer.take() {
            s.cursor.enter(None);
            s.pointer_inside = false;
            s.position = None;
            if let Some(lock) = s.lock.take() {
                lock.destroy();
            }
            s.locked = false;
            if let Some(bound) = s.confinement.take() {
                bound.destroy();
            }
            if let Some(relative) = s.relative_pointer.take() {
                relative.destroy();
            }
            s.remainder = [0.; 2];
            pointer.release();
            s.window.panel.release();
        }
    }
});
fn scan(code: u32) -> Option<usize> {
    Some(match code {
        1..=83 | 86..=88 => code as usize,
        96 => 156,
        97 => 157,
        98 => 181,
        99 => 183,
        100 => 184,
        102 => 199,
        103 => 200,
        104 => 201,
        105 => 203,
        106 => 205,
        107 => 207,
        108 => 208,
        109 => 209,
        110 => 210,
        111 => 211,
        125 => 219,
        126 => 220,
        127 => 221,
        _ => return None,
    })
}
fn keyboard_input(window: &Window, key: u32, down: bool) {
    let panel = &window.panel;
    let Some(key) = scan(key) else { return };

    let current = panel.state();
    if panel.clipboard_key(1, key, down, current.pressed(key)) {
        return;
    }
    if down
        && (current.pressed(29) || current.pressed(157))
        && (current.pressed(42) || current.pressed(54))
        && !current.pressed(56)
        && !current.pressed(184)
    {
        match key {
            34 => {
                window.toggle_input();
                return;
            }
            24 => {
                panel.release();
                window.toggle_overlay();
                return;
            }
            35 => {
                let mut controls = window.controls();
                controls.overlay_hidden = !controls.overlay_hidden;
                window.set_controls(controls);
                return;
            }
            _ => {}
        }
    }
    if current.input != 0 {
        panel.change(|v| v.key(key, down));
    }
}

events!(wl_keyboard, WlKeyboard, |s, keyboard, event, _q| {
    if s.keyboard.as_ref() != Some(keyboard) {
        return;
    }
    let panel = &s.window.panel;
    match event {
        wl_keyboard::Event::Enter { surface, .. }
            if surface.id().protocol_id() == s.target.id().protocol_id() =>
        {
            s.focused = true;
            panel.clipboard_window(1);
        }
        wl_keyboard::Event::Leave { .. } if s.focused => {
            s.focused = false;
            panel.clipboard_window(0);
            panel.release();
        }
        wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(state),
            ..
        } if s.focused => {
            keyboard_input(&s.window, key, state == wl_keyboard::KeyState::Pressed);
        }
        _ => {}
    }
});
events!(locked, ZwpLockedPointerV1, |s, lock, event, _q| {
    if s.lock.as_ref() == Some(lock) {
        s.locked = matches!(event, locked::Event::Locked);
        s.cursor.invalidate();
        if !s.locked {
            s.window.panel.release();
        }
    }
});
fn delta(value: f64, remainder: &mut f64) -> u16 {
    let total = value + *remainder;
    let whole = total.trunc();
    *remainder = total - whole;
    whole as i32 as u16
}
events!(relative, ZwpRelativePointerV1, |s, rel, event, _q| {
    if s.relative_pointer.as_ref() != Some(rel) {
        return;
    }
    if let relative::Event::RelativeMotion {
        dx_unaccel,
        dy_unaccel,
        ..
    } = event
        && s.locked
        && s.focused
    {
        let dx = delta(dx_unaccel, &mut s.remainder[0]);
        let dy = delta(dy_unaccel, &mut s.remainder[1]);
        s.window.panel.change(|v| {
            if v.input == RELATIVE {
                v.x = v.x.wrapping_add(dx);
                v.y = v.y.wrapping_add(dy);
            }
        });
    }
});
fn absolute(
    source: (u32, u32),
    client: (u32, u32),
    x: f64,
    y: f64,
    drag: bool,
) -> Option<(u16, u16)> {
    // Wayland coordinates are fractional. Floor before testing the half-open
    // video bounds so the last fraction of a pixel stays inside the video.
    crate::presentation::absolute_pointer(
        crate::viewport::Viewport { source, client },
        (x.floor() as i16, y.floor() as i16),
        drag,
    )
}
// During an implicit Wayland grab, motion remains relative to the original
// surface. Continue in virtual desktop coordinates past the viewport edges.
fn desktop_point(
    view: crate::viewport::Viewport,
    x: f64,
    y: f64,
    index: usize,
    count: usize,
    drag: bool,
) -> Option<(u16, u16)> {
    if index >= count {
        return None;
    }
    let (index, x) = if drag && count > 1 {
        let [l, _, r, _] = view.rect()?;
        let width = f64::from((r - l).max(1));
        let offset = ((x - f64::from(l)) / width)
            .floor()
            .clamp(-(index as f64), (count - index - 1) as f64);
        (
            (index as isize + offset as isize) as usize,
            x - offset * width,
        )
    } else {
        (index, x)
    };
    let (x, y) = absolute(view.source, view.client, x, y, drag)?;
    Some((evoparseq_core::control::desktop_x(x, index, count), y))
}
#[test]
fn desktop_grab_continues_across_adjacent_outputs() {
    let point = |i, x, d| {
        desktop_point(
            crate::viewport::Viewport {
                source: (100, 100),
                client: (100, 100),
            },
            x,
            50.,
            i,
            3,
            d,
        )
    };
    assert_eq!(point(0, 100., true), point(1, 0., false));
    assert_eq!(point(2, -1., true), point(1, 99., false));
    assert_eq!(point(2, 500., true).unwrap().0, u16::MAX);
    assert_eq!(point(0, -100., true).unwrap().0, 1);
    assert_eq!(point(1, 100., false), None);
    assert_eq!(point(3, 10., false), None);
}
// Re-evaluate the last surface position for clicks after a focus or mode reset.
// A drag may finish at the boundary, but a new press in a bar stays local.
fn pointer_target(s: &State, input: u8, buttons: u8) -> (bool, Option<(u16, u16)>) {
    let Some((x, y)) = s.position else {
        return (true, None);
    };
    let count = s.window.count();
    if input == ABSOLUTE && count > 1 && buttons != 0 {
        return (
            false,
            desktop_point(
                crate::viewport::Viewport {
                    source: s.source,
                    client: s.size,
                },
                x,
                y - s.layout.map_or(0., |l| l.caption() as f64),
                s.window.index,
                count,
                true,
            ),
        );
    }
    if s.layout
        .is_some_and(|l| l.local(iced::Point::new(x as f32, y as f32)))
    {
        return (true, None);
    }
    if input != ABSOLUTE {
        return (false, None);
    }
    let y = y - s.layout.map_or(0., |l| l.caption() as f64);
    match desktop_point(
        crate::viewport::Viewport {
            source: s.source,
            client: s.size,
        },
        x,
        y,
        s.window.index,
        count,
        false,
    ) {
        Some(point) => (false, Some(point)),
        None if buttons != 0 => (true, absolute(s.source, s.size, x, y, true)),
        None => (true, None),
    }
}
events!(wl_pointer, WlPointer, |s, pointer, event, _q| {
    if s.pointer.as_ref() != Some(pointer) {
        return;
    }
    let panel = &s.window.panel;
    match &event {
        wl_pointer::Event::Enter {
            surface, serial, ..
        } => {
            s.position = None;
            s.pointer_inside = surface.id().protocol_id() == s.target.id().protocol_id();
            s.cursor.enter(s.pointer_inside.then_some(*serial));
        }
        wl_pointer::Event::Leave { .. } => {
            s.pointer_inside = false;
            s.position = None;
            s.cursor.enter(None);
        }
        _ => {}
    }
    if !s.pointer_inside {
        return;
    }
    if let wl_pointer::Event::Enter {
        surface_x,
        surface_y,
        ..
    }
    | wl_pointer::Event::Motion {
        surface_x,
        surface_y,
        ..
    } = &event
    {
        s.position = Some((*surface_x, *surface_y));
    }
    let current = panel.state();
    // A second button pressed on local chrome is not part of a remote drag.
    let new_press = matches!(
        &event,
        wl_pointer::Event::Button {
            state: WEnum::Value(wl_pointer::ButtonState::Pressed),
            ..
        }
    );
    let (local, point) = pointer_target(
        s,
        current.input,
        if new_press { 0 } else { current.buttons },
    );
    s.local = local;
    let release = matches!(
        &event,
        wl_pointer::Event::Button {
            state: WEnum::Value(wl_pointer::ButtonState::Released),
            ..
        }
    );
    if !s.focused || current.input == 0 {
        return;
    }
    match event {
        wl_pointer::Event::Motion { .. } | wl_pointer::Event::Enter { .. } => {
            if let Some((x, y)) = point {
                panel.change(|v| {
                    if v.input == ABSOLUTE {
                        v.x = x;
                        v.y = y;
                    }
                });
            }
        }
        _ if local && !s.locked && !release => return,
        wl_pointer::Event::Button {
            button,
            state: WEnum::Value(state),
            ..
        } => {
            let bit = match button {
                272 => 1,
                273 => 2,
                274 => 4,
                _ => return,
            };
            panel.change(|v| {
                if state == wl_pointer::ButtonState::Pressed {
                    if v.input == ABSOLUTE {
                        let Some((x, y)) = point else {
                            return;
                        };
                        v.x = x;
                        v.y = y;
                    }
                    v.buttons |= bit;
                } else {
                    if let Some((x, y)) = point
                        && v.input == ABSOLUTE
                        && v.buttons & bit != 0
                    {
                        v.x = x;
                        v.y = y;
                    }
                    v.buttons &= !bit
                }
            });
        }
        wl_pointer::Event::Axis {
            axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
            value,
            ..
        } => panel.wheel((-value * 12.).round() as i16),
        _ => {}
    }
});
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn letterbox_motion_roundtrips_through_the_host_control_decoder() {
        use evoparseq_core::control::State as Controls;
        let source = (1920, 1080);
        for (client, x, y, inside, expected) in [
            ((1920, 1013), 58.99, 500., false, 1),
            ((1920, 1013), 59., 500., true, 1),
            ((1920, 1013), 1859.99, 500., true, 65535),
            ((1920, 1013), 1860., 500., false, 65535),
            ((1920, 1200), 900., 59.99, false, 1),
            ((1920, 1200), 900., 60., true, 1),
            ((1920, 1200), 900., 1140., false, 65535),
        ] {
            assert_eq!(absolute(source, client, x, y, false).is_some(), inside);
            let (x, y) = absolute(source, client, x, y, true).unwrap();
            assert_eq!(if client.1 == 1013 { x } else { y }, expected);
            for buttons in [1, 0] {
                let state = Controls {
                    input: ABSOLUTE,
                    x,
                    y,
                    buttons,
                    ..Default::default()
                };
                assert_eq!(Controls::decode(&state.encode()).unwrap(), state);
            }
        }
    }
    #[test]
    fn native_input_respects_letterboxing_and_relative_fractions() {
        assert_eq!(
            absolute((100, 100), (200, 100), 50., 0., false),
            Some((1, 1))
        );
        assert_eq!(
            absolute((100, 100), (200, 100), 149., 99., false),
            Some((65535, 65535))
        );
        assert_eq!(absolute((0, 100), (200, 100), 0., 0., false), None);
        let mut rem = 0.;
        assert_eq!(delta(-0.75, &mut rem), 0);
        assert_eq!(delta(-0.5, &mut rem), u16::MAX);
        assert_eq!(delta(0.25, &mut rem), 0);
        assert_eq!(scan(97), Some(157));
        assert_eq!(scan(103), Some(200));
        assert_eq!(scan(255), None);
    }
}

#[test]
#[ignore = "Requires the isolated Mutter compositor in CI"]
fn isolated_linux_wayland_session() {
    let window = Arc::new(Window::new(Default::default()));
    let mut native = Native::new(window.clone(), (1920, 1080), None).unwrap();
    assert!(native.game_hint.is_none());
    native.dispatch().unwrap();
    assert!(native.size.0 > 0 && native.size.1 > 0);
    assert!(native.handles.display_handle().is_ok());
    assert!(native.handles.window_handle().is_ok());
    {
        let mut session = Window::new(Default::default());
        session.vrr = true;
        let session = Arc::new(session);
        session.layout.lock().unwrap().arrange(false, false, false);
        session.attach(native.handles.as_ref());
        let mut video = Native::new(
            session.clone(),
            (1920, 1080),
            Some(session.take_parent().unwrap()),
        )
        .unwrap();
        assert!(video.child.is_some() && video.top.is_none());
        assert_eq!(video.sample()["game_hint_sent"], video.game_hint.is_some());
        video.dispatch().unwrap();
        assert_eq!(video.size, (1280, 720));
        assert!(video.viewport.is_some());
        assert!(video.can_attach());
        assert!(video.update_original((1920, 1080)).unwrap());
        assert!(!video.update_original((1920, 1080)).unwrap());
        for (width, height, scale) in [(976., 576., 1.5), (1200., 700., 2.), (1280., 755., 1.)] {
            {
                let mut l = session.layout.lock().unwrap();
                l.size = iced::Size::new(width, height);
                l.scale = scale;
            }
            video.dispatch().unwrap();
            assert_eq!(video.size, (width as u32, height as u32 - 35));
            assert_eq!(
                video.buffer_size(),
                (
                    (width * scale).round() as u32,
                    ((height - 35.) * scale).round() as u32
                )
            );
        }
        session.layout.lock().unwrap().fullscreen = true;
        video.dispatch().unwrap();
        assert_eq!(video.size, (1280, 755));
        assert_eq!(video.original.unwrap().2, 0);
        assert!(!video.update_original((1920, 1080)).unwrap());
        video.restore_rendering();
        assert!(video.original.is_none());
        video.queue.roundtrip(&mut video.state).unwrap();
        video.state.focused = true;
        session.shown.store(true, Ordering::Release);
        video.dispatch().unwrap();
        assert_eq!(video.inhibitor.is_some(), video.idle.is_some());
        video.state.focused = false;
        video.dispatch().unwrap();
        assert!(video.inhibitor.is_none());
        video.state.focused = true;
        session.panel.change(|s| s.input = ABSOLUTE);
        let pointer = video.state.pointer.clone().unwrap();
        let q = video.queue.handle();
        let mut send = |event| {
            <State as Dispatch<wl_pointer::WlPointer, ()>>::event(
                &mut video.state,
                &pointer,
                event,
                &(),
                &video.connection,
                &q,
            )
        };
        for (surface, y, expected) in [
            (video.handles.surface.clone(), 300., 0),
            (native.handles.surface.clone(), 62., 0),
            (native.handles.surface.clone(), 300., 1),
        ] {
            send(wl_pointer::Event::Enter {
                serial: 0,
                surface,
                surface_x: 500.,
                surface_y: y,
            });
            send(wl_pointer::Event::Button {
                serial: 1,
                time: 0,
                button: 272,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
            });
            assert_eq!(session.panel.state().buttons, expected);
        }
        // Fullscreen 1280x755 has horizontal bars. Drag from the video
        // into the upper bar, release there, then try a fresh press.
        let mouse_button = |state| wl_pointer::Event::Button {
            serial: 2,
            time: 1,
            button: 272,
            state: WEnum::Value(state),
        };
        let motion = |surface_y| wl_pointer::Event::Motion {
            time: 1,
            surface_x: 80.,
            surface_y,
        };
        send(motion(10.));
        assert_eq!(session.panel.state().y, 1);
        assert_eq!(session.panel.state().buttons, 1);
        send(mouse_button(wl_pointer::ButtonState::Released));
        send(mouse_button(wl_pointer::ButtonState::Pressed));
        assert_eq!(session.panel.state().buttons, 0);
        send(motion(300.));
        assert!(session.panel.state().y > 1);
        assert!(!video.state.local);
        video.state.cursor.enter(Some(1));
        let cursor = &video.state.cursor;
        cursor.update(&video.state, &q);
        cursor.update(&video.state, &q);
        session.panel.change(|s| {
            s.input = ABSOLUTE;
            s.buttons = 1;
            s.display = 2;
        });
        *session.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
            cursor: Some(0),
            cursor_embedded: Some(false),
            hidden_during_drag: true,
            display: 2,
            ..Default::default()
        });
        cursor.update(&video.state, &q);
        assert_eq!(cursor.applied.get(), Some(pointer::Shape::Hidden));
        session.panel.change(|s| s.buttons = 0);
        cursor.update(&video.state, &q);
        assert_eq!(cursor.applied.get(), Some(pointer::Shape::Standard(32512)));
        session.panel.change(|s| s.input = RELATIVE);
        cursor.update(&video.state, &q);
        assert_eq!(cursor.applied.get(), Some(pointer::Shape::Hidden));
        session.panel.change(|s| s.input = ABSOLUTE);
        *session.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
            cursor_revision: Some(9),
            cursor_shape: Some(2),
            ..Default::default()
        });
        cursor.update(&video.state, &q);
        *session.panel.cursor_image.lock().unwrap() = Some((
            9,
            evoparseq_core::cursor_image::Image {
                width: 1,
                height: 1,
                hotspot: (0, 0),
                color: vec![0, 0, 0, 255],
                mask: vec![0; 4],
            },
        ));
        session.panel.cursor_ack.store(9, Ordering::Release);
        cursor.update(&video.state, &q);
        assert_eq!(cursor.applied.get(), Some(pointer::Shape::Bitmap(9)));
        video.queue.roundtrip(&mut video.state).unwrap();
    }
    let desktop = window.panel.desktop.get().unwrap();
    crate::clipboard::attach(&window, &native.connection);
    assert!(Arc::ptr_eq(desktop, window.panel.desktop.get().unwrap()));
    assert!(!desktop.active(0));
    assert!(desktop.read(0).is_none());
    assert!(
        desktop
            .write(0, "not authorized", desktop.sequence())
            .is_none()
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        use std::time::{Duration, Instant};
        let socket = super::register_display(&native).unwrap();
        let limit = Instant::now() + Duration::from_secs(2);
        // A decoded frame must not make an idle socket a blocking dependency.
        super::wait_for_event(&native, &window, &socket, true, limit)
            .await
            .unwrap();
        window.wake.notify_one();
        super::wait_for_event(&native, &window, &socket, false, limit)
            .await
            .unwrap();
        assert!(Instant::now() < limit);
        super::wait_for_event(&native, &window, &socket, false, Instant::now())
            .await
            .unwrap();
    });
    assert!(!window.ready());
    assert!(!window.controller_active());
    for fullscreen in [true, false] {
        window.fullscreen();
        native.dispatch().unwrap();
        assert_eq!(native.fullscreen, fullscreen);
        native.queue.roundtrip(&mut native.state).unwrap();
    }
    // A real session gets keyboard focus only after its first buffer is committed.
    // Present a synthetic clear on Mesa before requesting seat constraints.
    let gpu = crate::gui::platform::instance();
    let surface = gpu.create_surface(native.handles.clone()).unwrap();
    let adapter = runtime
        .block_on(gpu.request_adapter(&wgpu::RequestAdapterOptions {
            force_fallback_adapter: true,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .unwrap();
    let (device, queue) = runtime
        .block_on(adapter.request_device(&Default::default()))
        .unwrap();
    let config =
        super::configure_surface(&surface, &adapter, &device, (640, 360), false, false).unwrap();
    assert_eq!(config.present_mode, wgpu::PresentMode::Fifo);
    assert_eq!(config.desired_maximum_frame_latency, 1);
    // Inject presentation errors, then acquire and present on the real recovered surface.
    let mut surface = surface;
    for error in [wgpu::SurfaceError::Outdated, wgpu::SurfaceError::Lost] {
        surface = super::recover_surface(
            error.into(),
            surface,
            &gpu,
            &native,
            (&adapter, &device),
            false,
            &config,
        )
        .unwrap();
    }
    let frame = surface.get_current_texture().unwrap();
    let view = frame.texture.create_view(&Default::default());
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
    }
    queue.submit([encoder.finish()]);
    let _ = native.before_present(false);
    assert_eq!(native.state.feedback.pending(), 0);
    let _ = native.before_present(true);
    assert_eq!(
        native.state.feedback.pending(),
        usize::from(native.presentation.is_some())
    );
    frame.present();
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !native.state.focused {
        native.queue.roundtrip(&mut native.state).unwrap();
        assert!(
            std::time::Instant::now() < limit,
            "Test window did not receive Wayland keyboard focus"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    window.panel.change(|s| s.input = ABSOLUTE);
    window.shown.store(true, Ordering::Release);
    native.dispatch().unwrap();
    let sample = native.sample();
    assert_eq!(sample["idle_requested"], native.idle.is_some());
    assert_eq!(
        sample["feedback"].is_object(),
        native.presentation.is_some()
    );
    window.shown.store(false, Ordering::Release);
    native.dispatch().unwrap();
    assert!(native.inhibitor.is_none());
    assert!(!desktop.active(1));
    *window.panel.stats.lock().unwrap() = Some(evoparseq_core::control::Stats {
        permissions: [true, false, false],
        ..Default::default()
    });
    assert!(desktop.active(1));
    assert!(desktop.read(1).is_none());
    assert!(desktop.write(1, &"x".repeat(32769), 0).is_none());
    assert!(desktop.write(1, "stale", 1).is_none());
    // Worker acknowledgement only. The compositor may deny selection ownership.
    let stored = desktop.write(1, "isolated window", 0);
    assert_eq!(desktop.sequence(), stored.unwrap_or(0));
    *window.panel.stats.lock().unwrap() = None;
    assert!(!desktop.active(1));
    assert!(desktop.read(1).is_none());
    let q = native.queue.handle();
    {
        let keyboard = native
            .state
            .keyboard
            .clone()
            .expect("Mutter virtual keyboard");
        let surface = native.handles.surface.clone();
        let mut dispatch = |event| {
            <State as Dispatch<wl_keyboard::WlKeyboard, ()>>::event(
                &mut native.state,
                &keyboard,
                event,
                &(),
                &native.connection,
                &q,
            )
        };
        window.panel.change(|s| s.input = ABSOLUTE);
        dispatch(wl_keyboard::Event::Enter {
            serial: 1,
            surface: surface.clone(),
            keys: vec![],
        });
        dispatch(wl_keyboard::Event::Key {
            serial: 2,
            time: 0,
            key: 30,
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
        });
        assert!(window.panel.state().pressed(30));
        dispatch(wl_keyboard::Event::Leave { serial: 3, surface });
        assert!(!window.panel.state().pressed(30));
    }
    {
        let pointer = native
            .state
            .pointer
            .clone()
            .expect("Mutter virtual pointer");
        native.state.focused = true;
        native.state.pointer_inside = true;
        let (width, height) = native.state.size;
        window.panel.change(|s| s.input = ABSOLUTE);
        let mut dispatch = |event| {
            <State as Dispatch<wl_pointer::WlPointer, ()>>::event(
                &mut native.state,
                &pointer,
                event,
                &(),
                &native.connection,
                &q,
            )
        };
        dispatch(wl_pointer::Event::Motion {
            time: 0,
            surface_x: f64::from(width) / 2.,
            surface_y: f64::from(height) / 2.,
        });
        assert!(window.panel.state().x > 0);
        window.panel.release();
        for (button, mask) in [(272, 1), (273, 2), (274, 4), (275, 0)] {
            for (state, expected) in [
                (wl_pointer::ButtonState::Pressed, mask),
                (wl_pointer::ButtonState::Released, 0),
            ] {
                dispatch(wl_pointer::Event::Button {
                    serial: 0,
                    time: 0,
                    button,
                    state: WEnum::Value(state),
                });
                assert_eq!(window.panel.state().buttons, expected);
            }
        }
        // Reconcile each constraint with the live compositor before switching.
        let mut controls = window.controls();
        controls.capture = crate::session_controls::Capture::Mouse;
        window.set_controls(controls);
        native.dispatch().unwrap();
        native.queue.roundtrip(&mut native.state).unwrap();
        assert!(native.state.confinement.is_some());
        window.panel.change(|s| s.input = RELATIVE);
        native.dispatch().unwrap();
        native.queue.roundtrip(&mut native.state).unwrap();
        assert!(native.state.lock.is_some() && native.state.confinement.is_none());
        let proxy = native.state.relative_pointer.as_ref().unwrap().clone();
        native.state.locked = true;
        window.panel.change(|s| {
            s.x = 0;
            s.y = 0;
        });
        <State as Dispatch<relative::ZwpRelativePointerV1, ()>>::event(
            &mut native.state,
            &proxy,
            relative::Event::RelativeMotion {
                utime_hi: 0,
                utime_lo: 0,
                dx: 8.,
                dy: 2.,
                dx_unaccel: 4.,
                dy_unaccel: -1.,
            },
            &(),
            &native.connection,
            &q,
        );
        assert_eq!(
            (window.panel.state().x, window.panel.state().y),
            (4, u16::MAX)
        );
        native.state.focused = false;
        native.dispatch().unwrap();
        assert!(native.state.lock.is_none() && !native.state.locked);
        native.queue.roundtrip(&mut native.state).unwrap();
    }
    window.toggle_overlay();
    assert!(window.overlay_collapsed.load(Ordering::Acquire));
    window.request_stop();
    native.dispatch().unwrap();
    assert!(window.closing.load(Ordering::Acquire));
    assert!(!window.controller_active());
}

#[test]
fn keyboard_hid_and_local_shortcuts_are_separate() {
    let window = Window::new(Default::default());
    let panel = &window.panel;
    let key = |key, down| keyboard_input(&window, key, down);
    panel.change(|s| s.input = 0);
    key(30, true);
    assert!(!panel.state().pressed(30));
    panel.change(|s| s.input = ABSOLUTE);
    key(97, true);
    key(54, true);
    key(100, true);
    key(24, true);
    assert!(!window.overlay_collapsed.load(Ordering::Acquire));
    assert!(panel.state().pressed(24));
    key(24, false);
    key(100, false);
    key(24, true);
    assert!(window.overlay_collapsed.load(Ordering::Acquire));
    assert!(!panel.state().pressed(157));
    key(29, true);
    key(42, true);
    key(35, true);
    assert!(window.controls().overlay_hidden);
    assert!(!panel.state().pressed(42));
    key(29, true);
    key(47, true);
    assert!(!panel.state().pressed(47));
    key(29, false);
    key(47, true);
    assert!(panel.state().pressed(47));
    panel.release();
    assert!(!panel.state().pressed(47));
    key(255, true);
    for code in [
        96, 97, 98, 99, 100, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 125, 126, 127,
    ] {
        key(code, true);
        let index = scan(code).unwrap();
        assert!(index >= 128 && panel.state().pressed(index));
        key(code, false);
        assert!(!panel.state().pressed(index));
    }
}

#[test]
#[ignore = "Requires the isolated Sway compositor in CI"]
fn isolated_linux_keyboard_inhibitor() {
    let runtime = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let socket = std::os::unix::net::UnixStream::connect(runtime.join("wayland-1")).unwrap();
    let conn = Connection::from_socket(socket).unwrap();
    let (globals, queue) = registry_queue_init::<State>(&conn).unwrap();
    let q = &queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(q, 1..=4, ()).unwrap();
    let surface = compositor.create_surface(q, ());
    let mut shortcuts = crate::wayland_keys::Shortcuts::new(conn.clone(), surface.clone()).unwrap();
    assert!(shortcuts.available());
    for requested in [true, true, false, true, false] {
        shortcuts.update(requested);
        conn.roundtrip().unwrap();
        assert_eq!(shortcuts.requested(), requested);
    }
    drop(shortcuts);
    surface.destroy();
    conn.roundtrip().unwrap();
}
