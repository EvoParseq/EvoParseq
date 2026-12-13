# Native encoder ABI

Only API declarations are vendored. The application and build script are Rust;
no C/C++ implementation, helper, SDK binary or software encoder is built.
Clang parses these declarations during GitHub CI to generate target-correct Rust
layouts, including vendor packing and calling conventions. Runtime DLLs are
loaded from System32 only. Client builds do not enable this host dependency.

- AMD AMF v1.5.2, commit `eadd00804d5f7e5cd8c85d540073198312870776`,
  https://github.com/GPUOpen-LibrariesAndSDKs/AMF ; MIT (`vendor/amf/LICENSE.txt`).
- Intel libvpl v2.16.0, commit `778a66d6c6537f08eabb91955dbbf1bce3812894`,
  https://github.com/intel/libvpl ; MIT (`vendor/vpl/LICENSE`).

Header updates require ABI/lifecycle tests in CI. The DLL lifetime must exceed
every object, session, callback and function pointer obtained from it.
