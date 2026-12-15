//! Tells the lazaret command's build where these sources are, so it can build and embed init.

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    println!("cargo::metadata=source={dir}");
    println!("cargo::rerun-if-changed=build.rs");
}
