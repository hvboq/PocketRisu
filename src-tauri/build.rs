fn main() {
    #[cfg(not(feature = "desktop-shell"))]
    {
        println!("cargo::rustc-check-cfg=cfg(desktop)");
        println!("cargo::rustc-check-cfg=cfg(mobile)");
    }
    #[cfg(feature = "desktop-shell")]
    tauri_build::build()
}
