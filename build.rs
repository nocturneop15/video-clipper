// Extra libraries needed when FFmpeg is linked statically on Windows
// (ffmpeg-sys-next only links the FFmpeg libraries themselves when FFMPEG_DIR is used).
fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let dir = std::env::var("FFMPEG_DIR").unwrap_or_default();
        println!("cargo:rustc-link-search=native={dir}/lib");
        for lib in ["libx264", "bcrypt", "secur32", "ws2_32", "ole32", "user32", "strmiids", "mfuuid", "mfplat", "shlwapi", "crypt32", "advapi32"] {
            println!("cargo:rustc-link-lib={lib}");
        }
        println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    }
}
