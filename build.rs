use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=assets/uvc-lab.res");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        let resource =
            PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo manifest directory"))
                .join("assets/uvc-lab.res");
        println!("cargo:rustc-link-arg-bin=uvc-lab={}", resource.display());
    }
}
