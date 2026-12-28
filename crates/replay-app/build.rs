#[cfg(windows)]
fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
    println!("cargo:rerun-if-changed=../../Cargo.toml");
    // Reserve a 4 MiB main-thread stack (virtual address space only, 0 extra committed RAM) so
    // deep NVIDIA OpenGL/D3D11/WGC/egui startup call stacks never exhaust the default 1 MiB limit.
    println!("cargo:rustc-link-arg=/STACK:4194304");
    let mut res = winres::WindowsResource::new();
    res.set_icon("../../assets/icon.ico");
    res.set("ProductName", "rust-replay");
    res.set("FileDescription", "rust-replay — Zero-overhead Instant Replay & Recorder");
    if let Err(err) = res.compile() {
        panic!("Failed to compile Windows icon resource: {err}");
    }
}

#[cfg(not(windows))]
fn main() {}
