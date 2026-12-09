// Embed the application manifest (common controls v6, PerMonitorV2 DPI).
fn main() {
    let m = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("fenestra.manifest");
    println!("cargo:rerun-if-changed={}", m.display());
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", m.display());
    }
}
