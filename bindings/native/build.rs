fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64")
    {
        println!("cargo:rerun-if-changed=src/allocator.c");
        cc::Build::new()
            .include(std::env::var_os("DEP_MIMALLOC_INCLUDE_DIR").unwrap())
            .file("src/allocator.c")
            .compile("fw_allocator");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg-cdylib=-Wl,-install_name,@rpath/libfoliwarp_native.dylib");
    }
}
