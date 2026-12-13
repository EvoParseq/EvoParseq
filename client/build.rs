#[path = "../shared/build/windows_resources.rs"]
mod resources;
fn main() {
    // This consumer shares the documented MF/D3D backend, with vendor SDK
    // paths disabled. Recognize the shared source's feature name without
    // exposing any Cargo feature that could link those SDKs into this client.
    println!("cargo:rustc-check-cfg=cfg(feature, values(\"vendor-video\"))");
    resources::main();
}
