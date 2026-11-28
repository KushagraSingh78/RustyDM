fn main() {
    println!("cargo:rerun-if-changed=../../assets/rustydm.ico");
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/rustydm.ico");
        res.set("ProductName", "RustyDM");
        res.set("FileDescription", "RustyDM Download Manager");
        if let Err(err) = res.compile() {
            println!("cargo:warning=winresource skipped: {err}");
        }
    }
}
