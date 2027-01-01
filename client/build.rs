#[path = "../shared/build/windows_resources.rs"]
mod resources;
fn main() {
    println!("cargo:rustc-check-cfg=cfg(embedded_tailcat)");
    println!("cargo:rerun-if-env-changed=EVOPARSEQ_TAILCAT_DLL");
    if let Some(path) = std::env::var_os("EVOPARSEQ_TAILCAT_DLL") {
        println!(
            "cargo:rerun-if-changed={}",
            std::path::Path::new(&path).display()
        );
        println!("cargo:rustc-cfg=embedded_tailcat");
    }
    println!("cargo:rustc-check-cfg=cfg(evoparseq_product)");
    println!("cargo:rustc-cfg=evoparseq_product");
    println!("cargo:rustc-check-cfg=cfg(feature, values(\"vendor-video\"))");
    resources::main();
    println!("cargo:rustc-check-cfg=cfg(evohevc_embedded)");
    println!("cargo:rerun-if-changed=src/hevc_compute/kernel.rs");
    println!("cargo:rerun-if-changed=src/hevc_compute/movie_kernel.rs");
    #[cfg(windows)]
    if std::env::var("PROFILE").as_deref() == Ok("release")
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
    {
        compile_evohevc();
        println!("cargo:rustc-cfg=evohevc_embedded");
    }
}
#[cfg(windows)]
#[path = "src/hevc_compute/kernel.rs"]
mod kernel;
#[cfg(windows)]
#[path = "src/hevc_compute/movie_kernel.rs"]
mod movie_kernel;
#[cfg(windows)]
fn compile_evohevc() {
    let source = format!("{}\n{}", kernel::SOURCE, movie_kernel::SOURCE);
    for entry in [
        "cpuRows",
        "cpuBlocks",
        "cpuBlocksXe",
        "resetFrame",
        "inverse4",
        "inverse8",
        "inverse8Xe",
        "inverse16",
        "inverse16Xe",
        "inverse32",
        "inverse32Xe",
        "nativeDisplay",
        "movieMotion",
        "movieMotionXe",
        "fractionalMotion",
        "moviePredict",
        "moviePredictXe",
        "movieVertical",
        "movieHorizontal",
        "movieVerticalXe",
        "movieHorizontalXe",
        "movieClassify",
        "movieApply",
        "liveFinish",
        "liveDisplay",
        "upscaleDisplay",
    ] {
        compile_entry(&source, entry);
    }
}
#[cfg(windows)]
fn compile_entry(source: &str, entry: &str) {
    use windows::{
        core::{s, PCSTR},
        Win32::Graphics::Direct3D::Fxc::D3DCompile,
    };
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let name = std::ffi::CString::new(entry).unwrap();
    let mut blob = None;
    let mut diagnostics = None;
    // SAFETY: static, trusted shader text with no include callback.
    // The returned blobs own their data until the file write completes.
    unsafe {
        let result = D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(name.as_ptr().cast()),
            s!("cs_5_0"),
            0,
            0,
            &mut blob,
            Some(&mut diagnostics),
        );
        if let Some(log) = diagnostics {
            eprintln!(
                "{}",
                String::from_utf8_lossy(std::slice::from_raw_parts(
                    log.GetBufferPointer().cast(),
                    log.GetBufferSize()
                ))
            );
        }
        result.expect("EvoHEVC entropy shader");
        let binary = blob.expect("compiled shader");
        std::fs::write(
            out.join(format!("{entry}.dxbc")),
            std::slice::from_raw_parts(
                binary.GetBufferPointer().cast::<u8>(),
                binary.GetBufferSize(),
            ),
        )
        .expect("write EvoHEVC shader");
    }
}
