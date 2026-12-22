fn main() {
    println!("cargo::rerun-if-changed=ui/icon-small.svg");
    println!("cargo::rerun-if-changed=ui/icon.svg");
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("windows") => deskstream_app_icon::windows("deskstream", "DeskStream")
            .expect("could not embed the app icon"),
        Ok("macos") => {
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
            let image =
                deskstream_app_icon::menu_template().expect("could not rasterize menu template");
            assert_eq!(image.data().len(), 36 * 36 * 4);
            std::fs::write(out.join("menu-template.rgba"), image.data())
                .expect("could not write menu-template.rgba");
        }
        _ => {}
    }
}
