//! Embeds Darpan.ico, app.manifest, and version metadata on native Windows builds.
//! Skips rc.exe cleanly when cross-checking from Linux.

fn main() {
    println!("cargo:rerun-if-env-changed=DARPAN_REPO");
    println!("cargo:rerun-if-env-changed=DARPAN_UPDATE_PUBKEY");
    println!("cargo:rerun-if-env-changed=DARPAN_BUILD");
    println!("cargo:rerun-if-changed=../../packaging/Darpan.ico");
    println!("cargo:rerun-if-changed=../../packaging/app.manifest");
    println!("cargo:rerun-if-changed=../../ui/theme.css");
    println!("cargo:rerun-if-changed=../../ui/bridge.js");
    println!("cargo:rerun-if-changed=../../ui/connect.html");
    println!("cargo:rerun-if-changed=../../ui/connect.js");
    println!("cargo:rerun-if-changed=../../ui/files.html");
    println!("cargo:rerun-if-changed=../../ui/files.js");

    #[cfg(windows)]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("../../packaging/Darpan.ico");
            res.set_manifest_file("../../packaging/app.manifest");
            res.set("ProductName", "Darpan");
            res.set("FileDescription", "Darpan — remote desktop for your Linux computer");
            res.set("LegalCopyright", "MIT License");
            if let Err(err) = res.compile() {
                panic!("failed to compile Windows resources: {err}");
            }
        }
    }
}
