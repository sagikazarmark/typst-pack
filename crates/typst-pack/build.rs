fn main() {
    // Report the embedded release for VERSION and the pack manifest.
    // Pinning policy is enforced by tests/embedded_typst_gate.rs.
    println!("cargo:rerun-if-changed=embedded-typst.toml");
    let baseline: toml::Value = toml::from_str(include_str!("embedded-typst.toml"))
        .unwrap_or_else(|error| panic!("failed to parse embedded-typst.toml: {error}"));
    let version = baseline["typst"]["version"]
        .as_str()
        .expect("embedded-typst.toml must declare [typst] version");
    println!("cargo:rustc-env=TYPST_PACK_ENGINE_VERSION={version}");
}
