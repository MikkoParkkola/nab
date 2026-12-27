// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rustc-check-cfg=cfg(nab_sdk_patch)");
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let path = std::path::Path::new(&manifest_dir).join("Cargo.toml");
    let manifest = std::fs::read_to_string(&path).expect("read Cargo.toml");
    // `cargo publish` removes `[patch]` before it compiles the tarball.
    // The registry SDK has no ingress types, so that build must not see them.
    if manifest.contains("[patch.crates-io]") {
        println!("cargo:rustc-cfg=nab_sdk_patch");
    }

    // The macOS release build names the compiled `helpers/describe-picture.swift`
    // here; without it nab still builds and does not describe pictures.
    println!("cargo:rerun-if-env-changed=NAB_PICTURE_HELPER");
    let helper = std::env::var_os("NAB_PICTURE_HELPER").map_or_else(Vec::new, |path| {
        println!("cargo:rerun-if-changed={}", path.display());
        std::fs::read(&path).expect("read the file NAB_PICTURE_HELPER names")
    });
    let out = std::env::var_os("OUT_DIR").expect("OUT_DIR");
    std::fs::write(std::path::Path::new(&out).join("describe-picture"), helper)
        .expect("write the picture helper to OUT_DIR");
}
