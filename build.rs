fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    let driver = "src/field_layout/metal_driver.m";
    println!("cargo:rerun-if-changed={driver}");
    println!("cargo:rerun-if-changed=src/field_layout/metal_bindings.h");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=Metal");
    cc::Build::new()
        .file(driver)
        .flag("-fobjc-arc")
        .compile("cosmos_metal");
}
