// lzma-sdk-sys 0.1.2 does not compile MtCoder.c (plus MtDec.c and 7zStream.c for helpers it calls), which Lzma2Enc needs when
// multithreading is enabled. Compile the vendored copy (LZMA SDK 25.01, public domain).
fn main() {
    println!("cargo:rerun-if-changed=vendor/lzma-sdk");
    let mut build = cc::Build::new();
    // GNU ld resolves symbols in link order, and this library comes before lzma-sdk-sys,
    // which calls it: keep all of it (macOS ld64 does not need this).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        build.link_lib_modifier("+whole-archive");
    }
    build
        .file("vendor/lzma-sdk/MtCoder.c")
        .file("vendor/lzma-sdk/MtDec.c")
        .file("vendor/lzma-sdk/7zStream.c")
        .include("vendor/lzma-sdk")
        .opt_level(3)
        .warnings(false)
        .compile("e8_mtcoder");
}
