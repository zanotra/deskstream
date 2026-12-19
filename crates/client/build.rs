fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        deskstream_app_icon::windows("deskstream", "deskstream")
            .expect("could not embed the client icon");
    }
}
