fn main() {
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let version = format!("{version}.0");
    println!("cargo:rerun-if-changed=../../assets/logo/flit.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/logo/flit.ico");
        res.set("FileDescription", "Flit browser integration host");
        res.set("ProductName", "Flit");
        res.set("FileVersion", &version);
        res.set("ProductVersion", &version);
        res.set("OriginalFilename", "flit-host.exe");
        res.set("LegalCopyright", "GPL-3.0-or-later");
        res.compile()
            .expect("failed to compile Windows resources for flit-host.exe");
    }
}
