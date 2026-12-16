//! ABI declarations generated from pinned, unmodified vendor C API headers.
//! No C/C++ source or vendor dispatcher is compiled or linked into this crate.
// Naming follows the external ABI only; handwritten decoder code uses Rust names.
#[allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]
pub mod amf {
    include!(concat!(env!("OUT_DIR"), "/amf.rs"));
}
#[allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]
pub mod vpl {
    include!(concat!(env!("OUT_DIR"), "/vpl.rs"));
}
