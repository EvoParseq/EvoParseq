#[path = "../shared/build/windows_resources.rs"]
mod resources;
fn main() {
    println!("cargo:rustc-check-cfg=cfg(evoparseq_product)");
    println!("cargo:rustc-cfg=evoparseq_product");
    println!("cargo:rustc-check-cfg=cfg(feature, values(\"vendor-video\"))");
    resources::main();
    println!("cargo:rustc-check-cfg=cfg(evohevc_embedded)");
    println!("cargo:rerun-if-changed=src/hevc_compute/kernel.rs");
    #[cfg(windows)]
    if std::env::var("PROFILE").as_deref() == Ok("release")
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
    {
        compile_nv_entropy();
    }
}
// The entropy entry point owns one slice per group and does not use
// the layout macros. Compile it once for all release adapter layouts.
#[cfg(windows)]
#[path = "src/hevc_compute/kernel.rs"]
mod kernel;
#[cfg(windows)]
fn compile_nv_entropy() {
    use windows::{
        core::{s, PCSTR},
        Win32::Graphics::Direct3D::Fxc::D3DCompile,
    };
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let source = format!(
        "#define GROUP_X 16\n#define GROUP_Y 8\n#define GROUP_LANES 32\n{}",
        kernel::SOURCE
    );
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
            s!("nvEntropy"),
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
            out.join("nvEntropy.dxbc"),
            std::slice::from_raw_parts(
                binary.GetBufferPointer().cast::<u8>(),
                binary.GetBufferSize(),
            ),
        )
        .expect("write nvEntropy");
    }
    println!("cargo:rustc-cfg=evohevc_embedded");
}
