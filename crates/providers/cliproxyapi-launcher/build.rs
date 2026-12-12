fn main() {
    if std::env::var_os("CARGO_FEATURE_DESKTOP").is_some()
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        // The desktop launcher's final link needs the Common Controls v6 manifest.
        println!("cargo:rustc-link-arg-bin=mercury-cliproxyapi-desktop=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin=mercury-cliproxyapi-desktop=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'");
    }
}
