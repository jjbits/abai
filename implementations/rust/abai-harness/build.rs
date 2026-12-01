// The target this crate is built for, kept for the updater: a release has
// one package per target, and a program takes the one for its own.
fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=ABAI_TARGET={target}");
    println!("cargo:rerun-if-changed=build.rs");
}
