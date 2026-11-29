use std::env;

fn main() {
    println!("cargo:rerun-if-env-changed=EASYRAZER_VERSION");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let version =
        env::var("EASYRAZER_VERSION").unwrap_or_else(|_| env::var("CARGO_PKG_VERSION").unwrap());
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../ui/assets/icon.ico")
        .set_manifest_file("../ui/assets/easyrazer.manifest")
        .set("ProductName", "EasyRazer")
        .set("FileDescription", "EasyRazer tray")
        .set("OriginalFilename", "easyrazer-tray.exe")
        .set("ProductVersion", &version)
        .set("FileVersion", &version);
    res.compile().expect("Windows resources");
}
