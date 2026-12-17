fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        macstream_app_icon::windows("macstream", "macstream")
            .expect("could not embed the client icon");
    }
}
