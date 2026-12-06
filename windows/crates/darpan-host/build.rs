//! Embeds Darpan.ico and Windows version metadata into darpan-host.exe on native Windows builds.
//! Skips rc.exe cleanly when cross-checking from Linux.

fn main() {
    println!("cargo:rerun-if-changed=../../packaging/Darpan.ico");

    #[cfg(windows)]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("../../packaging/Darpan.ico");
            res.set("ProductName", "Darpan Host");
            res.set("FileDescription", "Darpan Host — share this PC over Tailscale");
            res.set("LegalCopyright", "MIT License");
            if let Err(err) = res.compile() {
                panic!("failed to compile Windows resources: {err}");
            }
        }
    }
}
