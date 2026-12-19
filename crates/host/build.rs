use std::{env, path::PathBuf};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let dir = PathBuf::from(env::var_os("OUT_DIR").expect("missing OUT_DIR"));
        deskstream_app_icon::menu_template()
            .expect("could not render the menu bar icon")
            .save_png(dir.join("menu.png"))
            .expect("could not save menu.png");
    }
}
