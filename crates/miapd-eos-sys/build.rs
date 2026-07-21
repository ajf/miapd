fn main() {
    if std::env::var_os("CARGO_FEATURE_SDK").is_none() {
        // No EOS SDK on this machine (the common case for local dev/CI).
        // The `sdk` feature gates all C++ compilation; see crates/miapd-eos-sys/README.md.
        return;
    }

    let sdk_dir = std::env::var("EOS_SDK_DIR")
        .expect("EOS_SDK_DIR must point at the on-switch EOS SDK headers/libs when building with --features sdk");

    println!("cargo:rerun-if-env-changed=EOS_SDK_DIR");
    println!("cargo:rerun-if-changed=cpp/shim.cc");
    println!("cargo:rerun-if-changed=cpp/shim.h");
    println!("cargo:rerun-if-changed=src/bridge.rs");

    cxx_build::bridge("src/bridge.rs")
        .file("cpp/shim.cc")
        .include(format!("{sdk_dir}/include"))
        .include("cpp")
        .flag_if_supported("-std=c++17")
        .compile("miapd-eos-shim");

    println!("cargo:rustc-link-search=native={sdk_dir}/lib");
    // The runtime library EOS itself ships is `libeos.so` (confirmed via
    // `rpm -ql EosSdk` on the target switch), not `libeossdk`.
    println!("cargo:rustc-link-lib=dylib=eos");
}
