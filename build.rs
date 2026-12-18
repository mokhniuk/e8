// lzma-sdk-sys 0.1.2 does not compile MtCoder.c (plus MtDec.c and 7zStream.c for helpers it calls), which Lzma2Enc needs when
// multithreading is enabled. Compile the vendored copy (LZMA SDK 25.01, public domain).
fn main() {
    println!("cargo:rerun-if-changed=vendor/lzma-sdk");
    cc::Build::new()
        .file("vendor/lzma-sdk/MtCoder.c")
        .file("vendor/lzma-sdk/MtDec.c")
        .file("vendor/lzma-sdk/7zStream.c")
        .include("vendor/lzma-sdk")
        .opt_level(3)
        .warnings(false)
        .compile("e8_mtcoder");
}
