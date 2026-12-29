//! What the launcher asks of the OS: one copy running, starting at sign-in, whether to animate,
//! opening a file or a web page, and a last word when it cannot start.

#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod win;

#[cfg(target_os = "macos")]
pub use mac::{
    Instance, animates, carry_over_sign_in, copy_text, double_click_time, open_file, open_url,
    start_at_sign_in, starts_at_sign_in, tell,
};
#[cfg(windows)]
pub use win::{
    Instance, animates, attach_parent_console, carry_over_sign_in, copy_text, double_click_time,
    is_administrator, open_file, open_url, run_elevated, start_at_sign_in, starts_at_sign_in, tell,
};

/// Builds the macOS LaunchAgent property list for `exe` starting in the background at sign-in.
#[cfg(any(target_os = "macos", test))]
pub fn launch_agent_plist(exe: &std::path::Path, data_dir: Option<&std::path::Path>) -> String {
    let mut args = vec![
        exe.to_string_lossy().into_owned(),
        "--background".to_owned(),
    ];
    if let Some(dir) = data_dir {
        args.push("--data-dir".to_owned());
        args.push(dir.to_string_lossy().into_owned());
    }
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key>\n\
         \t<string>com.zanotra.deskstream</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n",
    );
    for arg in &args {
        xml.push_str("\t\t<string>");
        xml.push_str(&escape_xml(arg));
        xml.push_str("</string>\n");
    }
    xml.push_str(
        "\t</array>\n\
         \t<key>RunAtLoad</key>\n\
         \t<true/>\n\
         </dict>\n\
         </plist>\n",
    );
    xml
}

#[cfg(any(target_os = "macos", test))]
fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn launch_agent_plist_includes_background_and_escapes_xml() {
        let plist = launch_agent_plist(
            Path::new("/Users/me/Applications/deskstream.app/Contents/MacOS/deskstream"),
            Some(Path::new("/tmp/a&b/<dir>")),
        );
        assert!(plist.contains("<string>com.zanotra.deskstream</string>"));
        assert!(plist.contains("<string>--background</string>"));
        assert!(plist.contains("<string>--data-dir</string>"));
        assert!(plist.contains("<string>/tmp/a&amp;b/&lt;dir&gt;</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
    }

    #[test]
    fn launch_agent_plist_omits_data_dir_when_unset() {
        let plist = launch_agent_plist(Path::new("/Applications/deskstream"), None);
        assert!(!plist.contains("--data-dir"));
    }
}
