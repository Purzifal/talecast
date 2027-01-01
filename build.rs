//! Gives the Windows program its icon.

fn main() {
    println!("cargo:rerun-if-changed=src/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("src/icon.ico")
            .set("ProductName", "Talecast")
            .set("FileDescription", "Talecast")
            .compile()
            .expect("could not add the icon");
    }
}
