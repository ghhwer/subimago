// The JIT drops freshly compiled functions into the module's own function table, so JS
// needs to be able to reach (and grow) it. Only meaningful for the wasm32 build.
fn main() {
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        println!("cargo:rustc-cdylib-link-arg=--export-table");
        println!("cargo:rustc-cdylib-link-arg=--growable-table");
    }
}
