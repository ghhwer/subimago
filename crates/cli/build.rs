//! Which kernel and bases a project gets that names no version, and their checksums: `kernel-and-bases/manifest.toml`, or the file that
//! SUBIMAGO_MANIFEST names, as for `make test-install`.

use std::path::PathBuf;

fn main() {
    let own = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it")).join("../../kernel-and-bases/manifest.toml");
    let file = std::env::var_os("SUBIMAGO_MANIFEST").map_or(own, PathBuf::from);
    println!("cargo:rerun-if-env-changed=SUBIMAGO_MANIFEST");
    println!("cargo:rerun-if-changed={}", file.display());
    let to = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets it")).join("manifest.toml");
    std::fs::copy(&file, to).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
}
