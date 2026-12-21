use std::{env, path::PathBuf};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=../../tools/build-x264.sh");
        println!("cargo:rerun-if-changed=../../tools/toolchain.env");
        println!("cargo:rerun-if-changed=src/mac/encoder/x264.c");
        println!("cargo:rerun-if-env-changed=SDKROOT");
        let dir = PathBuf::from(env::var_os("OUT_DIR").expect("missing OUT_DIR"));
        let status = std::process::Command::new("bash")
            .arg("../../tools/build-x264.sh")
            .status()
            .expect("could not run the x264 build");
        assert!(status.success(), "x264 build failed with {status}");
        cc::Build::new()
            .include(&dir)
            .file("src/mac/encoder/x264.c")
            .compile("deskstream_x264");
        println!("cargo:rustc-link-search=native={}", dir.display());
        println!("cargo:rustc-link-lib=static=x264");
        deskstream_app_icon::menu_template()
            .expect("could not render the menu bar icon")
            .save_png(dir.join("menu.png"))
            .expect("could not save menu.png");
    }
}
