#[path = "build/windows_icon.rs"]
mod windows_icon;

fn main() {
    let icon =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../robotou-core/assets/robotou.ico");
    println!("cargo:rerun-if-changed={}", icon.display());

    if std::env::var_os("CARGO_CFG_TARGET_OS").as_deref() != Some(std::ffi::OsStr::new("windows"))
        || std::env::var_os("CARGO_CFG_TARGET_ENV").as_deref() != Some(std::ffi::OsStr::new("msvc"))
    {
        return;
    }

    let result = (|| -> std::io::Result<std::path::PathBuf> {
        let ico = std::fs::read(&icon)?;
        let resource = windows_icon::make_res(&ico)?;
        let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "Cargo did not set OUT_DIR")
        })?)
        .join("robotou-icon.res");
        std::fs::write(&output, resource)?;
        Ok(output)
    })();

    match result {
        Ok(resource) => println!("cargo:rustc-link-arg-bin=robotou={}", resource.display()),
        Err(error) => panic!("could not build the Windows executable icon: {error}"),
    }
}
