//! GetIconInfo/GetDIBits preserve both alpha color and AND/XOR cursor masks.
use super::Image;
use anyhow::{ensure, Result};
use std::ptr::{null, null_mut};
use windows_sys::Win32::{Graphics::Gdi::*, UI::WindowsAndMessaging::*};
struct Bitmaps(ICONINFO);
impl Drop for Bitmaps {
    fn drop(&mut self) {
        unsafe {
            if !self.0.hbmColor.is_null() {
                DeleteObject(self.0.hbmColor);
            }
            if !self.0.hbmMask.is_null() {
                DeleteObject(self.0.hbmMask);
            }
        }
    }
}
#[repr(C)]
struct Info {
    header: BITMAPINFOHEADER,
    colors: [RGBQUAD; 2],
}
unsafe fn read(bitmap: HBITMAP, width: u16, height: u16, bpp: u16) -> Result<Vec<u8>> {
    let mut info: Info = std::mem::zeroed();
    info.header.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    info.header.biWidth = width.into();
    info.header.biHeight = -i32::from(height);
    info.header.biPlanes = 1;
    info.header.biBitCount = bpp;
    info.header.biCompression = BI_RGB;
    info.colors[1] = RGBQUAD {
        rgbBlue: 255,
        rgbGreen: 255,
        rgbRed: 255,
        rgbReserved: 0,
    };
    let stride = (usize::from(width) * usize::from(bpp)).div_ceil(32) * 4;
    let mut pixels = vec![0; stride * usize::from(height)];
    let dc = GetDC(null_mut());
    ensure!(!dc.is_null(), "cursor bitmap DC unavailable");
    let lines = GetDIBits(
        dc,
        bitmap,
        0,
        height.into(),
        pixels.as_mut_ptr().cast(),
        (&mut info as *mut Info).cast(),
        DIB_RGB_COLORS,
    );
    ReleaseDC(null_mut(), dc);
    ensure!(lines == i32::from(height), "cursor bitmap read failed");
    Ok(pixels)
}
pub fn capture() -> Result<Image> {
    unsafe {
        let mut cursor: CURSORINFO = std::mem::zeroed();
        cursor.cbSize = size_of::<CURSORINFO>() as u32;
        ensure!(
            GetCursorInfo(&mut cursor) != 0 && !cursor.hCursor.is_null(),
            "host cursor unavailable"
        );
        let mut info: ICONINFO = std::mem::zeroed();
        ensure!(
            GetIconInfo(cursor.hCursor, &mut info) != 0,
            "cursor image unavailable"
        );
        let info = Bitmaps(info);
        let mut bitmap: BITMAP = std::mem::zeroed();
        let color = !info.0.hbmColor.is_null();
        let handle = if color {
            info.0.hbmColor
        } else {
            info.0.hbmMask
        };
        ensure!(
            GetObjectW(
                handle,
                size_of::<BITMAP>() as i32,
                (&mut bitmap as *mut BITMAP).cast()
            ) != 0,
            "cursor geometry unavailable"
        );
        let width = u16::try_from(bitmap.bmWidth)?;
        let height = u16::try_from(if color {
            bitmap.bmHeight
        } else {
            bitmap.bmHeight / 2
        })?;
        ensure!(
            width > 0
                && height > 0
                && usize::from(width) <= super::MAX_SIDE
                && usize::from(height) <= super::MAX_SIDE,
            "cursor exceeds bounds"
        );
        let image = Image {
            width,
            height,
            hotspot: (info.0.xHotspot.try_into()?, info.0.yHotspot.try_into()?),
            color: if color {
                read(info.0.hbmColor, width, height, 32)?
            } else {
                Vec::new()
            },
            mask: read(
                info.0.hbmMask,
                width,
                if color { height } else { height * 2 },
                1,
            )?,
        };
        image.validate()?;
        Ok(image)
    }
}
pub struct Cursor(pub usize);
impl Drop for Cursor {
    fn drop(&mut self) {
        unsafe {
            DestroyCursor(self.0 as HCURSOR);
        }
    }
}
impl Cursor {
    /// Create a private cursor on its owning UI thread; temporary GDI objects
    /// are released after CreateIconIndirect has copied their contents.
    pub fn create(image: &Image) -> Result<Self> {
        image.validate()?;
        unsafe {
            let mut color = null_mut();
            if !image.color.is_empty() {
                let info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: image.width.into(),
                        biHeight: -i32::from(image.height),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB,
                        ..std::mem::zeroed()
                    },
                    ..std::mem::zeroed()
                };
                let mut bits = null_mut();
                color =
                    CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
                ensure!(
                    !color.is_null() && !bits.is_null(),
                    "cursor color allocation failed"
                );
                std::ptr::copy_nonoverlapping(image.color.as_ptr(), bits.cast(), image.color.len());
            }
            // CreateBitmap uses WORD-aligned rows, unlike the DWORD-aligned wire DIB.
            let source_stride = usize::from(image.width).div_ceil(32) * 4;
            let dest_stride = usize::from(image.width).div_ceil(16) * 2;
            let rows = usize::from(image.height) * if image.color.is_empty() { 2 } else { 1 };
            let mut mask = Vec::with_capacity(rows * dest_stride);
            for row in image.mask.chunks_exact(source_stride) {
                mask.extend_from_slice(&row[..dest_stride]);
            }
            let objects = Bitmaps(ICONINFO {
                fIcon: 0,
                xHotspot: image.hotspot.0.into(),
                yHotspot: image.hotspot.1.into(),
                hbmColor: color,
                hbmMask: CreateBitmap(image.width.into(), rows as i32, 1, 1, mask.as_ptr().cast()),
            });
            ensure!(
                !objects.0.hbmMask.is_null(),
                "cursor mask allocation failed"
            );
            let cursor = CreateIconIndirect(&objects.0);
            ensure!(!cursor.is_null(), "custom cursor creation failed");
            Ok(Self(cursor as usize))
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn owned_color_and_monochrome_cursors_keep_geometry_without_touching_system_cursor() {
        for color in [vec![255; 3 * 2 * 4], Vec::new()] {
            let image = Image {
                width: 3,
                height: 2,
                hotspot: (2, 1),
                mask: vec![0; if color.is_empty() { 16 } else { 8 }],
                color,
            };
            let cursor = Cursor::create(&image).unwrap();
            unsafe {
                let mut info: ICONINFO = std::mem::zeroed();
                assert_ne!(GetIconInfo(cursor.0 as HCURSOR, &mut info), 0);
                let info = Bitmaps(info);
                assert_eq!((info.0.xHotspot, info.0.yHotspot), (2, 1));
                assert_eq!(info.0.fIcon, 0);
                assert_eq!(info.0.hbmColor.is_null(), image.color.is_empty());
                let height = if image.color.is_empty() { 4 } else { 2 };
                assert_eq!(
                    read(info.0.hbmMask, 3, height, 1).unwrap().len(),
                    image.mask.len()
                );
            }
        }
        let bad = Image {
            width: 0,
            height: 0,
            hotspot: (0, 0),
            color: Vec::new(),
            mask: Vec::new(),
        };
        assert!(Cursor::create(&bad).is_err());
    }
}
