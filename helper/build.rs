use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=../src/diagnostics.c");
    cc::Build::new()
        .file("../src/diagnostics.c")
        .compile("elite_diagnostics");
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("libusb");
    let header = root.join("include/libusb.h");
    let library = root.join("lib");
    println!("cargo:rerun-if-changed={}", header.display());
    println!(
        "cargo:rerun-if-changed={}",
        library.join("libusb-1.0.a").display()
    );
    println!("cargo:rustc-link-search=native={}", library.display());
    println!("cargo:rustc-link-lib=static=usb-1.0");
    for framework in ["IOKit", "CoreFoundation", "Security"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
    println!("cargo:rustc-link-lib=objc");

    bindgen::Builder::default()
        .header(header.to_string_lossy())
        .allowlist_function("libusb_(init|exit|get_device|get_device_list|free_device_list|get_device_descriptor|control_transfer|get_session_data|open|close|detach_kernel_driver|attach_kernel_driver|get_configuration|set_configuration|get_config_descriptor_by_value|free_config_descriptor|claim_interface|release_interface|set_interface_alt_setting|interrupt_transfer|error_name)")
        .allowlist_type("libusb_error")
        .generate_comments(false)
        .layout_tests(false)
        .generate()
        .expect("generate the ABI for the bundled libusb header")
        .write_to_file(PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("libusb.rs"))
        .expect("write libusb bindings");
}
