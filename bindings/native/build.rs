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
        println!("cargo:rustc-link-arg-cdylib=-Wl,-dead_strip_dylibs");
        // Use dyld's page-local pointer fixups on Apple Silicon. Keep the
        // deployment target and normal system-font framework loading intact.
        if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
            println!("cargo:rustc-link-arg-cdylib=-Wl,-fixup_chains");
        }
        println!("cargo:rustc-link-arg-cdylib=-Wl,-install_name,@rpath/libfoliwarp_native.dylib");
    }
}
