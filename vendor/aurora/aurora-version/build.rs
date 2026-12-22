// Modified for Marionette (2026-12-22): Aurora's Git-tag version lookup is
// replaced by the version in this workspace's Cargo.toml.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let version = std::env::var("CARGO_PKG_VERSION").expect("Cargo supplies the version");
    println!("cargo:rustc-env=AURORA_UPDATE_TEST_BUILD=0");
    println!("cargo:rustc-env=AURORA_COMPILED_VERSION={version}");
    println!("cargo:rustc-env=AURORA_LOGIN_VERSION={version}.0");
    println!("cargo:rustc-env=AURORA_BUILD_COMMIT=unknown");
}
