fn main() {
    println!("cargo:rerun-if-changed=src/diagnostics.c");
    cc::Build::new()
        .file("src/diagnostics.c")
        .compile("elite_diagnostics");
}
