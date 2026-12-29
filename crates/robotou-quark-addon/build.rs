use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=ROBOTOU_QUARK_HELPER");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("quark-workspace");
    let bytes = match env::var_os("ROBOTOU_QUARK_HELPER") {
        Some(path) => {
            let path = PathBuf::from(path);
            println!("cargo:rerun-if-changed={}", path.display());
            let bytes = fs::read(path).expect("read the Linux workspace helper");
            assert!(bytes.starts_with(b"\x7fELF") && bytes.len() <= 8 * 1024 * 1024);
            bytes
        }
        None => Vec::new(),
    };
    fs::write(out, bytes).unwrap();
}
