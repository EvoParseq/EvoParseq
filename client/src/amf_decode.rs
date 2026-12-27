//! AMF decoder. Every output lease spans the renderer submission.
use crate::video_stream::Codec;
use anyhow::{ensure, Context, Result};
use evoparseq_native_decode_sys::amf::*;
use std::{
    ffi::c_void,
    ptr::null_mut,
    time::{Duration, Instant},
};
use windows::{
    core::{w, Interface},
    Win32::Graphics::Direct3D11::*,
};
fn check(code: AMF_RESULT, step: &str) -> Result<()> {
    ensure!(code == AMF_OK, "AMF {step} failed (status={code})");
    Ok(())
}
macro_rules! call {
    ($object:expr, $method:ident $(, $arg:expr)*) => {{
        let object = $object;
        ((*(*object).pVtbl).$method.context(concat!("AMF missing ", stringify!($method)))?)(object $(, $arg)*)
    }};
}

/// All AMF reference-counted C objects inherit the AMFInterface prefix.
pub(crate) struct Owned<T>(*mut T);
impl<T> Owned<T> {
    fn new(raw: *mut T) -> Result<Self> {
        ensure!(!raw.is_null(), "AMF returned a null object");
        // SAFETY: successful vendor creation returns an AMFInterface-derived
        // object. Validate the inherited release entry before taking ownership.
        unsafe {
            let base = raw.cast::<AMFInterface>();
            ensure!(!(*base).pVtbl.is_null(), "AMF returned a null vtable");
            ensure!((*(*base).pVtbl).Release.is_some(), "AMF missing Release");
        }
        Ok(Self(raw))
    }
}
impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        // SAFETY: Owned holds one acquired reference and a validated prefix;
        // driver library stays loaded until all objects have been released.
        unsafe {
            let base = self.0.cast::<AMFInterface>();
            ((*(*base).pVtbl).Release.unwrap())(base);
        }
    }
}

fn integer(value: i64) -> AMFVariantStruct {
    let mut result = AMFVariantStruct {
        type_: AMF_VARIANT_INT64,
        ..Default::default()
    };
    result.__bindgen_anon_1.int64Value = value;
    result
}
fn boolean(value: bool) -> AMFVariantStruct {
    let mut result = AMFVariantStruct {
        type_: AMF_VARIANT_BOOL,
        ..Default::default()
    };
    result.__bindgen_anon_1.boolValue = value as amf_bool;
    result
}

pub(super) struct Decoder {
    component: Owned<AMFComponent>,
    context: Owned<AMFContext>,
    _library: Option<libloading::os::windows::Library>,
}
impl Decoder {
    pub(super) unsafe fn open(
        device: &ID3D11Device,
        codec: Codec,
        width: u32,
        height: u32,
        ten_bit: bool,
    ) -> Result<Self> {
        let library = libloading::os::windows::Library::load_with_flags("amfrt64.dll", 0x800)
            .context("AMD AMF driver runtime unavailable in System32")?;
        let init = library
            .get::<AMFInit_Fn>(b"AMFInit\0")?
            .context("AMF missing init")?;
        let mut factory = null_mut();
        let version = ((AMF_VERSION_MAJOR as u64) << 48)
            | ((AMF_VERSION_MINOR as u64) << 32)
            | ((AMF_VERSION_RELEASE as u64) << 16)
            | AMF_VERSION_BUILD_NUM as u64;
        check(init(version, &mut factory), "initialize")?;
        ensure!(
            !factory.is_null() && !(*factory).pVtbl.is_null(),
            "AMF null factory"
        );
        let mut context = null_mut();
        check(
            call!(factory, CreateContext, &mut context),
            "create_context",
        )?;
        let context = Owned::new(context)?;
        check(
            call!(context.0, InitDX11, device.as_raw(), AMF_DX11_0),
            "attach_d3d11_device",
        )?;
        let mut component = null_mut();
        check(
            call!(
                factory,
                CreateComponent,
                context.0,
                match codec {
                    Codec::H264 => w!("AMFVideoDecoderUVD_H264_AVC"),
                    Codec::Hevc => w!("AMFVideoDecoderHW_H265_HEVC"),
                    Codec::Av1 => w!("AMFVideoDecoderHW_AV1"),
                }
                .as_ptr(),
                &mut component
            ),
            "create decoder",
        )?;
        let component = Owned::new(component)?;
        check(
            call!(
                component.0,
                SetProperty,
                w!("SurfaceCopy").as_ptr(),
                boolean(false)
            ),
            "disable surface copy",
        )?;
        check(
            call!(
                component.0,
                SetProperty,
                w!("ReorderMode").as_ptr(),
                integer(2)
            ),
            "low latency",
        )?;
        check(
            call!(
                component.0,
                Init,
                if ten_bit {
                    AMF_SURFACE_P010
                } else {
                    AMF_SURFACE_NV12
                },
                width as i32,
                height as i32
            ),
            "initialize decoder",
        )?;
        Ok(Self {
            component,
            context,
            _library: Some(library),
        })
    }
    pub(super) unsafe fn decode(
        &mut self,
        bytes: &[u8],
        consume: impl FnOnce(&ID3D11Texture2D, u32, u32, crate::direct_output::Lease) -> Result<()>,
    ) -> Result<()> {
        let mut input = null_mut();
        check(
            call!(
                self.context.0,
                AllocBuffer,
                AMF_MEMORY_HOST,
                bytes.len() as _,
                &mut input
            ),
            "input",
        )?;
        let input = Owned::new(input)?;
        ensure!(call!(input.0, GetSize) >= bytes.len(), "short AMF buffer");
        let ptr = call!(input.0, GetNative).cast::<u8>();
        ensure!(!ptr.is_null(), "empty AMF input");
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        check(
            call!(self.component.0, SubmitInput, input.0.cast()),
            "submit",
        )?;
        let until = Instant::now() + Duration::from_secs(2);
        let data = loop {
            let mut ptr = null_mut();
            let status = call!(self.component.0, QueryOutput, &mut ptr);
            if !ptr.is_null() {
                let frame = Owned::new(ptr)?;
                check(status, "decode")?;
                break frame;
            }
            ensure!(
                matches!(status, AMF_REPEAT | AMF_OK) && Instant::now() < until,
                "AMF decoder stalled"
            );
            std::thread::sleep(Duration::from_micros(250));
        };
        ensure!(
            call!(data.0, GetDataType) == AMF_DATA_SURFACE
                && call!(data.0, GetMemoryType) == AMF_MEMORY_DX11,
            "not DX11"
        );
        let iid = AMFGuid {
            data1: 0x3075dbe3,
            data2: 0x8718,
            data3: 0x4cfa,
            data41: 0x86,
            data42: 0xfb,
            data43: 0x21,
            data44: 0x14,
            data45: 0xc0,
            data46: 0xa5,
            data47: 0xa4,
            data48: 0x51,
        };
        let mut raw: *mut c_void = null_mut();
        check(call!(data.0, QueryInterface, &iid, &mut raw), "surface")?;
        let surface = Owned::new(raw.cast::<AMFSurface>())?;
        let plane = call!(surface.0, GetPlaneAt, 0);
        ensure!(!plane.is_null(), "no AMF luma");
        let ptr = call!(plane, GetNative);
        let texture = ID3D11Texture2D::from_raw_borrowed(&ptr).context("no AMF texture")?;
        consume(
            texture,
            call!(plane, GetWidth) as u32,
            call!(plane, GetHeight) as u32,
            crate::direct_output::Lease::Amd { _surface: surface },
        )
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            if let Some(close) = (*(*self.component.0).pVtbl).Terminate {
                close(self.component.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static RELEASED: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn release_context(_: *mut AMFContext) -> amf_long {
        0
    }
    unsafe extern "C" fn release_component(_: *mut AMFComponent) -> amf_long {
        0
    }
    #[repr(C)]
    struct Buffer {
        base: AMFBuffer,
        bytes: [u8; 8],
    }
    unsafe extern "C" fn release_buffer(b: *mut AMFBuffer) -> amf_long {
        drop(Box::from_raw(b.cast::<Buffer>()));
        RELEASED.fetch_add(1, Ordering::Relaxed);
        0
    }
    unsafe extern "C" fn size(_: *mut AMFBuffer) -> usize {
        8
    }
    unsafe extern "C" fn native(b: *mut AMFBuffer) -> *mut c_void {
        (*b.cast::<Buffer>()).bytes.as_mut_ptr().cast()
    }
    unsafe extern "C" fn alloc(
        _: *mut AMFContext,
        _: AMF_MEMORY_TYPE,
        _: usize,
        out: *mut *mut AMFBuffer,
    ) -> AMF_RESULT {
        static VT: std::sync::LazyLock<AMFBufferVtbl> =
            std::sync::LazyLock::new(|| AMFBufferVtbl {
                Release: Some(release_buffer),
                GetSize: Some(size),
                GetNative: Some(native),
                ..Default::default()
            });
        *out = Box::into_raw(Box::new(Buffer {
            base: AMFBuffer { pVtbl: &*VT },
            bytes: [0; 8],
        }))
        .cast();
        AMF_OK
    }
    unsafe extern "C" fn submit(_: *mut AMFComponent, data: *mut AMFData) -> AMF_RESULT {
        if (*data.cast::<Buffer>()).bytes == [9; 8] {
            AMF_OK
        } else {
            AMF_FAIL
        }
    }
    unsafe extern "C" fn output(_: *mut AMFComponent, _: *mut *mut AMFData) -> AMF_RESULT {
        AMF_FAIL
    }
    #[test]
    fn driver_errors_release_compressed_input_and_never_present() {
        let c = AMFComponentVtbl {
            Release: Some(release_component),
            SubmitInput: Some(submit),
            QueryOutput: Some(output),
            ..Default::default()
        };
        let x = AMFContextVtbl {
            Release: Some(release_context),
            AllocBuffer: Some(alloc),
            ..Default::default()
        };
        let mut component = AMFComponent { pVtbl: &c };
        let mut context = AMFContext { pVtbl: &x };
        let mut decoder = Decoder {
            component: Owned::new(&mut component).unwrap(),
            context: Owned::new(&mut context).unwrap(),
            _library: None,
        };
        for (bytes, step) in [
            (&[0; 9][..], "short"),
            (&[1; 8], "submit"),
            (&[9; 8], "stalled"),
        ] {
            let err =
                unsafe { decoder.decode(bytes, |_, _, _, _| panic!("unexpected presentation")) }
                    .unwrap_err();
            assert!(err.to_string().contains(step));
        }
        assert_eq!(RELEASED.load(Ordering::Relaxed), 3);
        assert!(Owned::<AMFContext>::new(null_mut()).is_err());
    }
}
