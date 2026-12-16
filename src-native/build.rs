#[path = "../shared/build/windows_resources.rs"]
mod resources;
fn main() {
    println!("cargo:rustc-check-cfg=cfg(evoparseq_product)");
    resources::main();
}
