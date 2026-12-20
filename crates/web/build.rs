// The JIT drops freshly compiled functions into the module's own function table, so JS
// needs to be able to reach (and grow) it. Only meaningful for the wasm builds (32- and 64-bit).
fn main() {
    if std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|a| a.starts_with("wasm")) {
        println!("cargo:rustc-cdylib-link-arg=--export-table");
        println!("cargo:rustc-cdylib-link-arg=--growable-table");
    }
}
