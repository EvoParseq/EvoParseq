//! Cursor surfaces are independent of the Vulkan video swapchain.
use super::*;
use evoparseq_core::cursor_image::Image;
use std::{
    cell::{Cell, RefCell},
    fs::File,
    io::Write,
    os::fd::{AsFd, FromRawFd},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shape {
    Hidden,
    Standard(u16),
    Bitmap(u32),
}

fn choose(
    input: u8,
    local: bool,
    embedded: bool,
    code: Option<u8>,
    hint: Option<u8>,
    revision: Option<u32>,
) -> Shape {
    if local || input == 0 {
        return Shape::Standard(32512);
    }
    if input == RELATIVE || embedded {
        return Shape::Hidden;
    }
    if let Some(id) = revision {
        return Shape::Bitmap(id);
    }
    Shape::Standard(evoparseq_core::cursor::for_input(input, code, hint).unwrap_or(32512))
}
fn name(id: u16) -> &'static str {
    match id {
        32513 => "text",
        32514 => "wait",
        32515 => "crosshair",
        32516 => "up_arrow",
        32642 => "nwse-resize",
        32643 => "nesw-resize",
        32644 => "ew-resize",
        32645 => "ns-resize",
        32646 => "move",
        32648 => "not-allowed",
        32649 => "pointer",
        32650 => "progress",
        32651 => "help",
        _ => "default",
    }
}

// Wayland ARGB8888 uses premultiplied BGRA bytes on little endian.
// AND/XOR inversion has no equivalent on an independent cursor plane.
fn pixels(image: &Image) -> Option<Vec<u8>> {
    image.validate().ok()?;
    let w = usize::from(image.width);
    let h = usize::from(image.height);
    if image.color.chunks_exact(4).any(|p| p[3] != 0) {
        // Image::color is already premultiplied by contract.
        return Some(image.color.clone());
    }
    let stride = w.div_ceil(32) * 4;
    let mut out = Vec::with_capacity(w * h * 4);
    for i in 0..w * h {
        let bit = 0x80 >> (i % w % 8);
        let at = i / w * stride + (i % w) / 8;
        let masked = image.mask[at] & bit != 0;
        if image.color.is_empty() {
            let xor = image.mask[at + h * stride] & bit != 0;
            let v = if xor { 255 } else { 0 };
            out.extend_from_slice(&[v, v, v, if masked && !xor { 0 } else { 255 }]);
        } else if masked {
            out.extend_from_slice(&[0; 4]);
        } else {
            out.extend_from_slice(&image.color[i * 4..i * 4 + 3]);
            out.push(255);
        }
    }
    Some(out)
}
fn backing(image: &Image) -> Option<File> {
    let bytes = pixels(image)?;
    // SAFETY: NUL-terminated static name. A successful call returns a
    // fresh owned descriptor, transferred exactly once to File.
    let fd = unsafe { libc::memfd_create(c"evoparseq-pointer".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(&bytes).ok()?;
    Some(file)
}
pub(super) struct Cursor {
    surface: wl_surface::WlSurface,
    shm: Option<wl_shm::WlShm>,
    theme: RefCell<Option<wayland_cursor::CursorTheme>>,
    serial: Option<u32>,
    pub(super) applied: Cell<Option<Shape>>,
}
impl Cursor {
    pub(super) fn new(
        conn: &Connection,
        comp: &wl_compositor::WlCompositor,
        shm: Option<wl_shm::WlShm>,
        q: &QueueHandle<State>,
    ) -> Self {
        let theme = shm
            .as_ref()
            .and_then(|s| wayland_cursor::CursorTheme::load(conn, s.clone(), 24).ok());
        Self {
            surface: comp.create_surface(q, ()),
            shm,
            theme: RefCell::new(theme),
            serial: None,
            applied: Cell::new(None),
        }
    }
    pub(super) fn enter(&mut self, serial: Option<u32>) {
        self.serial = serial;
        self.invalidate();
    }
    pub(super) fn invalidate(&self) {
        self.applied.set(None);
    }
    pub(super) fn update(&self, s: &State, q: &QueueHandle<State>) {
        let (Some(serial), Some(pointer)) = (self.serial, s.pointer.as_ref()) else {
            return;
        };
        let panel = &s.window.panel;
        let state = panel.state();
        let input = state.input;
        let (embedded, code, hint, rev) = panel
            .stats
            .lock()
            .unwrap()
            .as_ref()
            .map(|v| {
                (
                    crate::session_controls::suppress_local_cursor(&state, v),
                    v.cursor,
                    v.cursor_shape,
                    v.cursor_revision,
                )
            })
            .unwrap_or_default();
        let local = !s.focused || (s.local && !s.locked);
        let revision = rev.filter(|id| panel.cursor_ack.load(Ordering::Acquire) == *id);
        let desired = choose(input, local, embedded, code, hint, revision);
        if self.applied.get() == Some(desired) {
            return;
        }
        self.invalidate();
        if desired == Shape::Hidden {
            pointer.set_cursor(serial, None, 0, 0);
            self.applied.set(Some(desired));
            return;
        }
        let show = |buf: &wl_buffer::WlBuffer, x: i32, y: i32| {
            pointer.set_cursor(serial, Some(&self.surface), x, y);
            self.surface.attach(Some(buf), 0, 0);
            self.surface.damage(0, 0, i32::MAX, i32::MAX);
            self.surface.commit();
        };
        if let Shape::Bitmap(id) = desired
            && let Some(shm) = &self.shm
        {
            let image = panel
                .cursor_image
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(r, _)| *r == id)
                .map(|(_, i)| i.clone());
            if let Some(img) = image
                && let Some(file) = backing(&img)
            {
                let (w, h) = (i32::from(img.width), i32::from(img.height));
                let pool = shm.create_pool(file.as_fd(), w * h * 4, q, ());
                let buf = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, q, ());
                pool.destroy();
                show(&buf, img.hotspot.0.into(), img.hotspot.1.into());
                // Immutable one-shot storage is never reused or modified.
                buf.destroy();
                self.applied.set(Some(desired));
                return;
            }
        }
        let id = match desired {
            Shape::Standard(id) => id,
            _ => evoparseq_core::cursor::resource(hint).unwrap_or(32512),
        };
        if let Some(theme) = self.theme.borrow_mut().as_mut() {
            for n in [name(id), "left_ptr"] {
                if let Some(c) = theme.get_cursor(n)
                    && c.image_count() > 0
                {
                    let (x, y) = c[0].hotspot();
                    show(&c[0], x as i32, y as i32);
                    self.applied.set(Some(Shape::Standard(id)));
                    break;
                }
            }
        }
    }
}
impl Drop for Cursor {
    fn drop(&mut self) {
        self.surface.destroy();
    }
}

#[test]
fn pointer_modes_and_resources() {
    for (i, id) in evoparseq_core::cursor::RESOURCES
        .iter()
        .copied()
        .enumerate()
    {
        assert_eq!(
            choose(ABSOLUTE, false, false, None, Some(i as u8 + 1), None),
            Shape::Standard(id)
        );
        assert!(!name(id).is_empty());
    }
    assert_eq!(name(32513), "text");
    assert_eq!(name(32644), "ew-resize");
    assert_eq!(
        choose(RELATIVE, false, false, None, None, Some(3)),
        Shape::Hidden
    );
    assert_eq!(
        choose(RELATIVE, true, false, None, None, Some(3)),
        Shape::Standard(32512)
    );
    assert_eq!(
        choose(ABSOLUTE, false, true, None, None, None),
        Shape::Hidden
    );
    assert_eq!(
        choose(ABSOLUTE, false, false, None, None, Some(3)),
        Shape::Bitmap(3)
    );
}
#[test]
fn pointer_alpha_and_masks() {
    let mut i = Image {
        width: 3,
        height: 1,
        hotspot: (2, 0),
        color: vec![],
        mask: vec![0x80, 0, 0, 0, 0x20, 0, 0, 0],
    };
    assert_eq!(
        pixels(&i).unwrap(),
        [0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255]
    );
    assert_eq!(backing(&i).unwrap().metadata().unwrap().len(), 12);
    i.mask.truncate(4);
    i.color = vec![0; 12];
    assert_eq!(pixels(&i).unwrap()[7], 255);
    i.color[4..8].copy_from_slice(&[80, 120, 160, 180]);
    assert_eq!(pixels(&i).unwrap(), i.color);
    i.hotspot.0 = 3;
    assert!(pixels(&i).is_none());
}
