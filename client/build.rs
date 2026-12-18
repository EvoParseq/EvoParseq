#[path = "../shared/build/windows_resources.rs"]
mod resources;
fn main() {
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
        compile_nv_entropy();
        println!("cargo:rustc-cfg=evohevc_embedded");
    }
}
// The entropy entry point owns one slice per group and does not use
// the layout macros. Compile it once for all release adapter layouts.
#[cfg(windows)]
#[path = "src/hevc_compute/kernel.rs"]
mod kernel;
#[cfg(windows)]
#[path = "src/hevc_compute/movie_kernel.rs"]
mod movie_kernel;
#[cfg(windows)]
fn compile_nv_entropy() {
    let source = format!(
        "#define GROUP_X 16\n#define GROUP_Y 8\n#define GROUP_LANES 32\n{}",
        kernel::SOURCE
    );
    compile_entry(&source, "nvEntropy");
    let source = format!(
        "{source}\n{}\n{}\n{}",
        movie_kernel::LIVE,
        movie_kernel::SOURCE,
        movie_kernel::OUTPUT
    );
    for entry in [
        "cpuRows",
        "cpuBlocks",
        "movieIndex",
        "movieEntropy",
        "movieInverse",
        "movieMotion",
        "moviePredict",
        "movieVertical",
        "movieHorizontal",
        "movieClassify",
        "movieApply",
        "liveFinish",
        "liveDisplay",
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
        .expect("write nvEntropy");
    }
}
