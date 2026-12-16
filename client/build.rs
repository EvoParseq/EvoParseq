#[path = "../shared/build/windows_resources.rs"]
mod resources;
fn main() {
    println!("cargo:rustc-check-cfg=cfg(evoparseq_product)");
    println!("cargo:rustc-cfg=evoparseq_product");
    println!("cargo:rustc-check-cfg=cfg(feature, values(\"vendor-video\"))");
    resources::main();
}
