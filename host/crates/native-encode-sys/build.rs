use std::{env, error::Error, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let out = PathBuf::from(env::var("OUT_DIR")?);
    println!("cargo:rerun-if-changed=vendor");
    for (name, headers, pattern) in [
        (
            "amf",
            vec!["amf/core/Factory.h", "amf/components/VideoEncoderVCE.h"],
            "AMF.*|amf_.*",
        ),
        (
            "vpl",
            vec!["vpl/mfxvideo.h", "vpl/mfxdispatcher.h"],
            "mfx.*|MFX_.*",
        ),
    ] {
        let mut builder = bindgen::Builder::default()
            .clang_arg("-x")
            .clang_arg("c")
            .allowlist_type(pattern)
            .allowlist_var(pattern)
            .ignore_functions()
            .prepend_enum_name(false)
            .derive_default(true)
            .layout_tests(true)
            .generate_comments(false);
        for header in headers {
            builder = builder.header(root.join("vendor").join(header).to_string_lossy());
        }
        builder
            .generate()?
            .write_to_file(out.join(format!("{name}.rs")))?;
    }
    Ok(())
}
