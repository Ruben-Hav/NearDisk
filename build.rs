fn main() {
    println!("cargo:rerun-if-changed=assets/neardisk.ico");
    winfsp::build::winfsp_link_delayload();
    let mut res = winresource::WindowsResource::new();
    res.set("ProductName", "NearDisk");
    res.set("FileDescription", "NearDisk");
    if std::path::Path::new("assets/neardisk.ico").exists() {
        res.set_icon("assets/neardisk.ico");
    }
    res.compile().expect("embed Windows resources");
}
