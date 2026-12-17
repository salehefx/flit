fn main() {
    println!("cargo:rerun-if-changed=../../assets/logo/flit.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/logo/flit.ico");
        res.set("FileDescription", "Flit browser integration host");
        res.set("ProductName", "Flit");
        res.set("FileVersion", "0.1.0.0");
        res.set("ProductVersion", "0.1.0.0");
        res.set("OriginalFilename", "flit-host.exe");
        res.set("LegalCopyright", "GPL-3.0-or-later");
        res.compile()
            .expect("failed to compile Windows resources for flit-host.exe");
    }
}
