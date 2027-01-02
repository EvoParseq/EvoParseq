//! Optional RTX Video SDK 1.1 D3D11 adapter. No CPU pixel access.
//! The public C ABI is bound directly; no NVIDIA sample implementation is copied.
use crate::video_output::RtxReport;
use windows::{
    core::Interface,
    Win32::{
        Foundation::RECT,
        Graphics::{Direct3D11::*, Dxgi::Common::*},
    },
};
mod timing;

fn margins((w, h): (u32, u32), [l, t, r, b]: [i32; 4]) -> anyhow::Result<([RECT; 4], usize)> {
    let (w, h) = (w as i32, h as i32);
    anyhow::ensure!(
        l >= 0 && t >= 0 && r > l && b > t && r <= w && b <= h,
        "Invalid RTX viewport"
    );
    let mut rects = [RECT::default(); 4];
    let mut count = 0;
    for [left, top, right, bottom] in [[0, 0, w, t], [0, b, w, h], [0, t, l, b], [r, t, w, b]] {
        if left < right && top < bottom {
            rects[count] = RECT {
                left,
                top,
                right,
                bottom,
            };
            count += 1;
        }
    }
    Ok((rects, count))
}

struct Bars {
    back: ID3D11Texture2D,
    view: ID3D11RenderTargetView,
    context: ID3D11DeviceContext1,
}
impl Bars {
    unsafe fn new(ctx: &ID3D11DeviceContext, back: &ID3D11Texture2D) -> anyhow::Result<Self> {
        let device = ctx.GetDevice()?;
        let mut opts = D3D11_FEATURE_DATA_D3D11_OPTIONS::default();
        device.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS,
            std::ptr::from_mut(&mut opts).cast(),
            std::mem::size_of_val(&opts) as u32,
        )?;
        anyhow::ensure!(opts.ClearView.as_bool(), "Partial GPU clear unavailable");
        let mut view = None;
        device.CreateRenderTargetView(back, None, Some(&mut view))?;
        Ok(Self {
            back: back.clone(),
            view: view.ok_or_else(windows::core::Error::from_thread)?,
            context: ctx.cast()?,
        })
    }
}

pub struct Surfaces {
    pub input: ID3D11Texture2D,
    key: (u32, u32, DXGI_FORMAT),
}

impl Surfaces {
    unsafe fn new(
        device: &ID3D11Device,
        source: (u32, u32),
        format: DXGI_FORMAT,
    ) -> anyhow::Result<Self> {
        let texture = |size: (u32, u32), flags: u32| -> windows::core::Result<ID3D11Texture2D> {
            let mut resource = None;
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: size.0,
                    Height: size.1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: flags,
                    ..Default::default()
                },
                None,
                Some(&mut resource),
            )?;
            resource.ok_or_else(windows::core::Error::from_thread)
        };
        let input = texture(
            source,
            (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        )?;
        Ok(Self {
            input,
            key: (source.0, source.1, format),
        })
    }
}

pub struct Vsr {
    sdk: sdk::Instance,
    bars: Option<Bars>,
    pub report: RtxReport,
    clock: Option<timing::Clock>,
    surfaces: Option<Surfaces>,
    quality: u8,
}
impl Vsr {
    pub unsafe fn new(device: &ID3D11Device, quality: u8) -> anyhow::Result<Self> {
        anyhow::ensure!((1..=4).contains(&quality), "Invalid RTX VSR quality");
        Ok(Self {
            sdk: sdk::Instance::new(device)?,
            bars: None,
            report: RtxReport {
                quality,
                state: "Ready",
                ..Default::default()
            },
            clock: timing::Clock::new(device).ok(),
            surfaces: None,
            quality,
        })
    }
    // No RTV or backbuffer reference may survive ResizeBuffers.
    pub fn release_output(&mut self) {
        self.bars = None;
        self.report = RtxReport {
            quality: self.quality,
            state: "Ready",
            ..Default::default()
        };
        if let Some(clock) = &mut self.clock {
            clock.reset();
        }
    }
    /// One source-sized conversion target reused across frames. The swap chain supplies the output UAV.
    /// The caller skips VSR when the viewport does not upscale in both dimensions.
    pub unsafe fn prepare(
        &mut self,
        device: &ID3D11Device,
        source: (u32, u32),
        format: DXGI_FORMAT,
    ) -> anyhow::Result<&Surfaces> {
        let key = (source.0, source.1, format);
        if self.surfaces.as_ref().is_none_or(|s| s.key != key) {
            self.release_output();
            self.surfaces = Some(Surfaces::new(device, source, format)?);
        }
        Ok(self.surfaces.as_ref().unwrap())
    }

    pub unsafe fn evaluate(
        &mut self,
        context: &ID3D11DeviceContext,
        back: &ID3D11Texture2D,
        size: (u32, u32),
        target: [i32; 4],
    ) -> anyhow::Result<()> {
        let surfaces = self
            .surfaces
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("VSR surfaces missing"))?;
        let (bars, n) = margins(size, target)?;
        // GetDesc reads only resource metadata. Even identical viewports
        // can refer to different buffers. Without UAV support the
        // SDK demo would copy a temporary output. Use ordinary rendering instead.
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        back.GetDesc(&mut desc);
        anyhow::ensure!(
            (desc.Width, desc.Height) == size
                && desc.Format == surfaces.key.2
                && desc.BindFlags & D3D11_BIND_UNORDERED_ACCESS.0 as u32 != 0,
            "Invalid RTX direct output"
        );
        if n > 0 && self.bars.as_ref().is_none_or(|v| v.back != *back) {
            self.bars = Some(Bars::new(context, back)?);
        }
        let [l, t, r, b] = target;
        let output = [(r - l) as u32, (b - t) as u32];
        if self.report.target != output {
            if let Some(clock) = &mut self.clock {
                clock.reset();
            }
            self.report = RtxReport {
                quality: self.quality,
                source: [surfaces.key.0, surfaces.key.1],
                target: output,
                ..Default::default()
            };
        }
        // Make NGX the final writer. No RTV operation may follow its UAV writes.
        if let Some(v) = self.bars.as_ref().filter(|_| n > 0) {
            v.context
                .ClearView(&v.view, &[0., 0., 0., 1.], Some(&bars[..n]));
        }
        let measure = self
            .clock
            .as_mut()
            .is_some_and(|clock| clock.begin(context, &mut self.report));
        let result = self
            .sdk
            .evaluate(context, surfaces, back, target, self.quality);
        if let Some(clock) = self.clock.as_mut().filter(|_| measure) {
            clock.end(context);
        }
        // Balance Begin/End even on failure, but invalidate the interval
        // and drop cached views before returning to the fallback renderer.
        if let Err(error) = result {
            self.release_output();
            return Err(error);
        }
        self.report.state = "Active";
        self.report.evaluated += 1;
        Ok(())
    }
}

mod sdk {
    use super::*;
    use std::{
        ffi::{c_char, c_void},
        os::windows::ffi::OsStrExt,
        path::Path,
        ptr::null_mut,
    };
    use windows::{core::Interface, Win32::Graphics::Direct3D10::ID3D10Multithread};

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(path: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }
    const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x100;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;

    /// Return a regular Win32 absolute directory for NGX feature discovery.
    /// std::fs::canonicalize() on Windows usually returns a verbatim \\?\\ path.
    /// NVIDIA NGX appends feature names using '/', which may produce invalid
    /// paths when combined with a verbatim Win32 prefix. Do not change the
    /// verified filesystem location, only the spelling passed to the SDK.
    ///
    /// The returned UTF-16 buffer has one trailing NUL and owns its storage
    /// until NVSDK_NGX_D3D11_Init returns.
    fn ngx_search_directory(root: &Path) -> anyhow::Result<(Vec<u16>, bool)> {
        anyhow::ensure!(root.is_absolute(), "NGX runtime directory must be absolute");
        let mut path: Vec<u16> = root.as_os_str().encode_wide().collect();
        anyhow::ensure!(!path.contains(&0), "NGX runtime directory contains a NUL");
        // Match the Windows separator spelling expected by NGX's path builder.
        for unit in &mut path {
            if *unit == b'/' as u16 {
                *unit = b'\\' as u16;
            }
        }
        const SLASH: u16 = b'\\' as u16;
        const VERBATIM: [u16; 4] = [SLASH, SLASH, b'?' as u16, SLASH];
        const VERBATIM_UNC: [u16; 8] = [
            SLASH,
            SLASH,
            b'?' as u16,
            SLASH,
            b'U' as u16,
            b'N' as u16,
            b'C' as u16,
            SLASH,
        ];
        let mut removed_prefix = false;
        if path.starts_with(&VERBATIM_UNC) {
            let mut normal = vec![SLASH, SLASH];
            normal.extend_from_slice(&path[VERBATIM_UNC.len()..]);
            path = normal;
            removed_prefix = true;
        } else if path.starts_with(&VERBATIM) {
            path.drain(..VERBATIM.len());
            removed_prefix = true;
        }
        let drive = path.len() >= 3
            && matches!(path[0], 65..=90 | 97..=122)
            && path[1] == b':' as u16
            && path[2] == SLASH;
        let unc = path.len() > 4
            && path.starts_with(&[SLASH, SLASH])
            && path[2] != SLASH
            && path[2..].contains(&SLASH);
        anyhow::ensure!(
            drive || unc,
            "NGX runtime directory has an unsupported path form"
        );
        // The SDK may use legacy Win32 file APIs. Avoid handing it a normal
        // path that already exceeds traditional MAX_PATH and cannot resolve.
        anyhow::ensure!(
            path.len() < 248,
            "NGX runtime directory exceeds Win32 path limit"
        );
        path.push(0);
        Ok((path, removed_prefix))
    }

    // The private bridge v3 ABI retains an optional callback argument, but
    // production passes None: no vendor SDK messages are collected or logged.
    type SdkLogCallback = unsafe extern "C" fn(*const c_char, u32, u32);

    #[repr(C)]
    #[derive(Default)]
    struct CreateDiagnostics {
        stage: u32,
        sdk_result: u32,
        available: i32,
    }
    type Create = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        *const u16,
        *mut *mut c_void,
        *mut CreateDiagnostics,
        Option<SdkLogCallback>,
    ) -> u32;
    type Evaluate = unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        u32,
        u32,
        *const i32,
        u32,
    ) -> u32;
    type Destroy = unsafe extern "C" fn(*mut c_void);
    type Abi = unsafe extern "C" fn() -> u32;

    struct Library(*mut c_void);
    impl Drop for Library {
        fn drop(&mut self) {
            unsafe {
                FreeLibrary(self.0);
            }
        }
    }
    impl Library {
        unsafe fn open(path: &std::path::Path) -> anyhow::Result<Self> {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let module = LoadLibraryExW(
                wide.as_ptr(),
                null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            anyhow::ensure!(
                !module.is_null(),
                "Cannot load the verified NVIDIA NGX bridge"
            );
            Ok(Self(module))
        }
        unsafe fn symbol<T: Copy>(&self, symbol: &'static [u8]) -> anyhow::Result<T> {
            let ptr = GetProcAddress(self.0, symbol.as_ptr());
            anyhow::ensure!(!ptr.is_null(), "NVIDIA NGX bridge ABI symbol missing");
            Ok(std::mem::transmute_copy(&ptr))
        }
    }

    struct ContextLock(ID3D10Multithread);
    impl ContextLock {
        unsafe fn enter(device: &ID3D11Device) -> anyhow::Result<Self> {
            let lock: ID3D10Multithread = device.cast()?;
            lock.Enter();
            Ok(Self(lock))
        }
    }
    impl Drop for ContextLock {
        fn drop(&mut self) {
            unsafe {
                self.0.Leave();
            }
        }
    }

    pub struct Instance {
        device: ID3D11Device,
        _library: Library,
        _files: crate::rtx_install::Verified,
        session: *mut c_void,
        evaluate: Evaluate,
        destroy: Destroy,
    }
    impl Instance {
        pub unsafe fn new(device: &ID3D11Device) -> anyhow::Result<Self> {
            let files = crate::rtx_install::verified()?;
            let root = &files.root;
            let library = Library::open(&root.join("evoparseq_ngx_bridge.dll"))?;
            let abi: Abi = library.symbol(b"evoparseq_ngx_bridge_abi\0")?;
            anyhow::ensure!(abi() == 3, "Unsupported NVIDIA NGX bridge ABI");
            let create: Create = library.symbol(b"evoparseq_ngx_create\0")?;
            let evaluate: Evaluate = library.symbol(b"evoparseq_ngx_evaluate\0")?;
            let destroy: Destroy = library.symbol(b"evoparseq_ngx_destroy\0")?;
            Self::initialize(device, files, library, create, evaluate, destroy)
        }
        unsafe fn initialize(
            device: &ID3D11Device,
            files: crate::rtx_install::Verified,
            library: Library,
            create: Create,
            evaluate: Evaluate,
            destroy: Destroy,
        ) -> anyhow::Result<Self> {
            let root = &files.root;
            // Use a normal absolute Win32 path when passing the *verified*
            // runtime directory into the NVIDIA SDK; leave the bridge path and
            // on-disk SHA-256 checks unchanged.
            let (path, _) = ngx_search_directory(root)?;
            let context = device.GetImmediateContext()?;
            let _lock = ContextLock::enter(device)?;
            let mut session = null_mut();
            let mut diagnostics = CreateDiagnostics::default();
            // Preserve the original direct-SDK init inputs: app=0,
            // API=0x15, D3D11 device/context and the same verified path list.
            let created = create(
                device.as_raw(),
                context.as_raw(),
                path.as_ptr(),
                &mut session,
                &mut diagnostics,
                None,
            );
            if created != 1 || session.is_null() {
                let stage = match diagnostics.stage {
                    1 => "invalid bridge ABI input",
                    2 => "NGX D3D11 initialization",
                    3 => "NGX D3D11 capability parameters",
                    4 => "NGX VSR availability query",
                    5 => "VSR.Available is false",
                    6 => "NGX VSR feature creation",
                    _ => "unknown NGX bridge initialization failure",
                };
                anyhow::bail!(
                    "NVIDIA NGX VSR failed at {stage}: status 0x{:08X}, available={}",
                    diagnostics.sdk_result,
                    diagnostics.available
                );
            }
            Ok(Self {
                device: device.clone(),
                _library: library,
                _files: files,
                session,
                evaluate,
                destroy,
            })
        }
        pub unsafe fn evaluate(
            &self,
            context: &ID3D11DeviceContext,
            surfaces: &Surfaces,
            back: &ID3D11Texture2D,
            rect: [i32; 4],
            quality: u8,
        ) -> anyhow::Result<()> {
            let _lock = ContextLock::enter(&self.device)?;
            anyhow::ensure!(
                (self.evaluate)(
                    self.session,
                    context.as_raw(),
                    surfaces.input.as_raw(),
                    back.as_raw(),
                    surfaces.key.0,
                    surfaces.key.1,
                    rect.as_ptr(),
                    u32::from(quality)
                ) == 1,
                "NVIDIA NGX VSR frame evaluation failed"
            );
            Ok(())
        }
    }
    impl Drop for Instance {
        fn drop(&mut self) {
            unsafe {
                let _lock = ContextLock::enter(&self.device).ok();
                (self.destroy)(self.session);
            }
        }
    }

    #[test]
    fn warp_reuses_the_conversion_target_and_passes_the_output_directly() {
        use windows::Win32::{Foundation::HMODULE, Graphics::Direct3D::D3D_DRIVER_TYPE_WARP};
        unsafe extern "C" fn create(
            device: *mut c_void,
            _: *mut c_void,
            _: *const u16,
            out: *mut *mut c_void,
            _: *mut CreateDiagnostics,
            _: Option<SdkLogCallback>,
        ) -> u32 {
            *out = device;
            1
        }
        unsafe extern "C" fn reject(
            _: *mut c_void,
            _: *mut c_void,
            _: *const u16,
            _: *mut *mut c_void,
            diagnostics: *mut CreateDiagnostics,
            _: Option<SdkLogCallback>,
        ) -> u32 {
            (*diagnostics).stage = 5;
            0
        }
        unsafe extern "C" fn evaluate(
            _: *mut c_void,
            _: *mut c_void,
            input: *mut c_void,
            output: *mut c_void,
            w: u32,
            h: u32,
            rect: *const i32,
            q: u32,
        ) -> u32 {
            u32::from(
                input != output
                    && !output.is_null()
                    && (w, h, q) == (64, 48, 2)
                    && *rect.add(2) == 128,
            )
        }
        unsafe extern "C" fn destroy(_: *mut c_void) {}
        unsafe {
            let mut device = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
            let device = device.unwrap();
            let context = device.GetImmediateContext().unwrap();
            assert!(Vsr::new(&device, 5).is_err());
            let root = std::env::temp_dir();
            let lib = Library::open(
                &std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                    .join("System32/kernel32.dll"),
            )
            .unwrap();
            assert!(lib.symbol::<Abi>(b"evoparseq_ngx_bridge_abi\0").is_err());
            let failed = Instance::initialize(
                &device,
                crate::rtx_install::fixture(root.clone()),
                lib,
                reject,
                evaluate,
                destroy,
            );
            assert!(failed
                .err()
                .unwrap()
                .to_string()
                .contains("VSR.Available is false"));
            let lib = Library::open(
                &std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                    .join("System32/kernel32.dll"),
            )
            .unwrap();
            let sdk = Instance::initialize(
                &device,
                crate::rtx_install::fixture(root),
                lib,
                create,
                evaluate,
                destroy,
            )
            .unwrap();
            let mut vsr = Vsr {
                sdk,
                surfaces: None,
                quality: 2,
                bars: None,
                report: Default::default(),
                clock: Some(timing::Clock::new(&device).unwrap()),
            };
            let format = DXGI_FORMAT_R8G8B8A8_UNORM;
            let ordinary = Surfaces::new(&device, (128, 96), format).unwrap().input;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            ordinary.GetDesc(&mut desc);
            desc.BindFlags |= D3D11_BIND_UNORDERED_ACCESS.0 as u32;
            let mut back = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut back))
                .unwrap();
            let back = back.unwrap();
            assert!(vsr
                .evaluate(&context, &back, (128, 96), [0, 0, 128, 96])
                .is_err());
            let input = vsr
                .prepare(&device, (64, 48), format)
                .unwrap()
                .input
                .clone();
            assert_eq!(vsr.prepare(&device, (64, 48), format).unwrap().input, input);
            assert!(vsr
                .evaluate(&context, &ordinary, (128, 96), [0, 0, 128, 96])
                .is_err());
            assert!(vsr
                .evaluate(&context, &back, (130, 96), [0, 0, 128, 96])
                .is_err());
            vsr.evaluate(&context, &back, (128, 96), [0, 0, 128, 96])
                .unwrap();
            // Replacement with unchanged dimensions must still be checked.
            assert!(vsr
                .evaluate(&context, &ordinary, (128, 96), [0, 0, 128, 96])
                .is_err());
            assert_eq!(vsr.report.evaluated, 1);
            vsr.evaluate(&context, &back, (128, 96), [0, 2, 128, 94])
                .unwrap();
            assert!(vsr.bars.is_some());
            assert_eq!(vsr.report.target, [128, 92]);
            vsr.release_output();
            assert!(vsr.bars.is_none());
            assert_eq!(vsr.report.evaluated, 0);
            assert_ne!(vsr.prepare(&device, (32, 24), format).unwrap().input, input);
            vsr.clock = Some(timing::Clock::new(&device).unwrap());
            assert!(vsr
                .evaluate(&context, &back, (128, 96), [0, 2, 128, 94])
                .is_err());
            assert!(vsr.bars.is_none());
            assert!(vsr.clock.as_ref().unwrap().discarding_sample());
            assert_eq!(vsr.report.samples, 0);
            assert_eq!(vsr.report.state, "Ready");
            // Even a second reset without a viewport must retire pending work.
            let clock = vsr.clock.as_mut().unwrap();
            *clock = timing::Clock::new(&device).unwrap();
            assert!(clock.begin(&context, &mut vsr.report));
            clock.end(&context);
            vsr.release_output();
            assert!(vsr.clock.as_ref().unwrap().discarding_sample());
        }
    }
    #[cfg(test)]
    mod search_directory_tests {
        use super::*;

        fn decode(wide: &[u16]) -> String {
            assert_eq!(wide.last().copied(), Some(0));
            String::from_utf16(&wide[..wide.len() - 1]).unwrap()
        }

        #[test]
        fn canonical_drive_directory_becomes_normal_windows_path() {
            let (wide, converted) = ngx_search_directory(Path::new(
                r"\\?\C:\Users\Test\AppData\Local\EvoParseq\vsr\1.1.0",
            ))
            .unwrap();
            assert!(converted);
            assert_eq!(
                decode(&wide),
                r"C:\Users\Test\AppData\Local\EvoParseq\vsr\1.1.0"
            );
        }

        #[test]
        fn canonical_unc_directory_retains_server_and_share() {
            let (wide, converted) =
                ngx_search_directory(Path::new(r"\\?\UNC\server\share\NGX")).unwrap();
            assert!(converted);
            assert_eq!(decode(&wide), r"\\server\share\NGX");
        }

        #[test]
        fn ordinary_path_is_preserved_and_slashes_are_normalized() {
            let (wide, converted) = ngx_search_directory(Path::new("C:/Users/Test/VSR")).unwrap();
            assert!(!converted);
            assert_eq!(decode(&wide), r"C:\Users\Test\VSR");
        }

        #[test]
        fn unicode_path_and_invalid_forms_are_handled_without_lossy_encoding() {
            let (wide, _) = ngx_search_directory(Path::new(r"\\?\C:\Felhasználó\VSR")).unwrap();
            assert_eq!(decode(&wide), r"C:\Felhasználó\VSR");
            assert!(ngx_search_directory(Path::new(r"relative\VSR")).is_err());
            assert!(ngx_search_directory(Path::new(r"\\?\Volume{0000}\VSR")).is_err());
        }
    }
}

#[test]
fn bars_exclude_every_video_pixel() {
    for [l, t, r, b] in [
        [0, 0, 8, 6],
        [1, 0, 7, 6],
        [0, 1, 8, 5],
        [1, 1, 6, 5],
        [0, 0, 7, 5],
    ] {
        let (rects, n) = margins((8, 6), [l, t, r, b]).unwrap();
        for y in 0..6 {
            for x in 0..8 {
                let hits = rects[..n]
                    .iter()
                    .filter(|a| (a.left..a.right).contains(&x) && (a.top..a.bottom).contains(&y))
                    .count();
                assert_eq!(
                    hits,
                    usize::from(!(l..r).contains(&x) || !(t..b).contains(&y))
                );
            }
        }
    }
    for bad in [[-1, 0, 8, 6], [0, 0, 9, 6], [0, 0, 8, 7], [1, 1, 1, 5]] {
        assert!(margins((8, 6), bad).is_err());
    }
}
