#[cfg(windows)]
fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
    println!("cargo:rerun-if-changed=../../Cargo.toml");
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
