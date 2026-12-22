//! Pure view model for the in-app Host page, header status pill, settings summary and tray menu.
//! Kept separate from the OS host runtime so every state renders in headless snapshots and tests
//! on any platform.

use deskstream_net::Pin;
use deskstream_net::identity::Fingerprint;
use deskstream_net::store::PairedClient;

use crate::ui::{PairedClientRow, Tone, ViewState};

/// Live host status rendered on the Home header pill, Settings index, Host page and tray menu.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostViewState {
    pub enabled: bool,
    pub running: bool,
    /// Displayed address, e.g. `"192.0.2.21"` or `"192.0.2.21:9000"`.
    pub address: String,
    /// Name of the client currently in session, if any.
    pub session_client: Option<String>,
    /// Active 6-digit pairing PIN formatted with a middle space, e.g. `"123 456"`.
    pub pairing_pin: Option<String>,
    /// Seconds remaining on the active pairing window.
    pub pairing_remaining_secs: Option<u64>,
    /// True on macOS when Screen Recording or Accessibility is missing.
    pub permissions_missing: bool,
    /// Why the host takes no connections: it failed to start, or it runs but encodes no video.
    pub error: Option<String>,
}

impl HostViewState {
    /// Use the same presentation of live host status in the window and snapshots.
    pub fn populate(
        &self,
        s: &mut ViewState,
        clients: &[PairedClient],
        active: Option<Fingerprint>,
    ) {
        s.paired_clients = paired_client_rows(clients, active);
        (s.host_badge, s.host_badge_tone) = self.header_badge();
        let (status, tone, detail) = self.status_card();
        s.host_enabled = self.enabled;
        s.host_running = self.running;
        s.host_status = status.into();
        s.host_status_tone = tone;
        s.host_detail = detail;
        s.host_address.clone_from(&self.address);
        s.host_session_client = self.session_client.clone().unwrap_or_default();
        s.host_pin = self.pairing_pin.clone().unwrap_or_default();
        s.host_pin_countdown = self.countdown_text();
    }

    /// Label and tone for the quiet header pill on the Home page. Empty label hides the pill.
    pub fn header_badge(&self) -> (String, Tone) {
        if !self.enabled {
            return (String::new(), Tone::Neutral);
        }
        if self.error.is_some() {
            return ("Host error".to_owned(), Tone::Error);
        }
        if let Some(client) = &self.session_client {
            return (format!("In use · {client}"), Tone::Warn);
        }
        if self.permissions_missing {
            return ("Permissions".to_owned(), Tone::Warn);
        }
        if self.running {
            return ("Hosting".to_owned(), Tone::Ok);
        }
        ("Starting".to_owned(), Tone::Neutral)
    }

    /// Status chip label, tone and explanatory line shown in the Host page's top card.
    pub fn status_card(&self) -> (&'static str, Tone, String) {
        if !self.enabled {
            return (
                "OFF",
                Tone::Neutral,
                "This computer is not accepting connections.".to_owned(),
            );
        }
        if let Some(error) = &self.error {
            return ("PROBLEM", Tone::Error, error.clone());
        }
        if let Some(client) = &self.session_client {
            return ("STREAMING", Tone::Warn, format!("Connected to {client}."));
        }
        if self.permissions_missing {
            return (
                "PERMISSIONS",
                Tone::Warn,
                "Screen Recording or Accessibility is off in macOS System Settings.".to_owned(),
            );
        }
        if self.running {
            return (
                "LISTENING",
                Tone::Ok,
                "Ready for paired devices to connect.".to_owned(),
            );
        }
        ("STARTING", Tone::Neutral, "Starting host…".to_owned())
    }

    /// Short summary shown under "Host" on the Settings index page.
    pub fn settings_summary(&self) -> String {
        if !self.enabled {
            return "Off".to_owned();
        }
        if self.error.is_some() {
            return "Problem".to_owned();
        }
        if let Some(client) = &self.session_client {
            return format!("Streaming to {client}");
        }
        if self.permissions_missing {
            return "Permissions needed".to_owned();
        }
        if self.running && !self.address.is_empty() {
            return format!("Listening on {}", self.address);
        }
        "On".to_owned()
    }

    /// Status item in the tray / menu bar menu; empty hides the host section in the menu.
    pub fn tray_status(&self) -> String {
        if !self.enabled {
            return String::new();
        }
        if self.error.is_some() {
            return "Hosting: problem".to_owned();
        }
        if let Some(client) = &self.session_client {
            return format!("Streaming to {client}");
        }
        if self.permissions_missing {
            return "Hosting: permissions needed".to_owned();
        }
        if self.running && !self.address.is_empty() {
            return format!("Hosting on {}", self.address);
        }
        "Hosting".to_owned()
    }

    /// Countdown caption for an open pairing PIN, e.g. `"Expires in 1:45"`.
    pub fn countdown_text(&self) -> String {
        match self.pairing_remaining_secs {
            Some(secs) if self.pairing_pin.is_some() => format_countdown(secs),
            _ => String::new(),
        }
    }
}

/// Why a host that started refuses every connection: it found no video encoder. The Windows host
/// encodes only with NVENC.
pub fn no_encoder(windows: bool) -> String {
    if windows {
        "This PC has no video encoder deskstream can use, so it refuses every connection. Hosting \
         on Windows needs an NVIDIA GPU with driver 570 or later."
            .to_owned()
    } else {
        "This computer has no video encoder deskstream can use, so it refuses every connection."
            .to_owned()
    }
}

/// Formats a 6-digit pairing PIN as `"123 456"`.
pub fn format_pin(pin: &Pin) -> String {
    let raw = pin.to_string();
    if raw.len() == 6 && raw.is_ascii() {
        format!("{} {}", &raw[..3], &raw[3..])
    } else {
        raw
    }
}

/// Formats remaining pairing window seconds as `"Expires in M:SS"`.
pub fn format_countdown(secs: u64) -> String {
    let minutes = secs / 60;
    let seconds = secs % 60;
    format!("Expires in {minutes}:{seconds:02}")
}

/// Builds the UI rows for paired clients allowed to connect to this host.
pub fn paired_client_rows(
    clients: &[PairedClient],
    active: Option<Fingerprint>,
) -> Vec<PairedClientRow> {
    clients
        .iter()
        .map(|client| PairedClientRow {
            name: client.name.as_str().into(),
            fingerprint: client.fingerprint.short(),
            share_clipboard: client.share_clipboard,
            connected: active == Some(client.fingerprint),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_badge_and_summaries_reflect_every_host_state() {
        let off = HostViewState::default();
        assert_eq!(off.header_badge(), (String::new(), Tone::Neutral));
        assert_eq!(off.settings_summary(), "Off");
        assert_eq!(off.tray_status(), "");

        let listening = HostViewState {
            enabled: true,
            running: true,
            address: "192.0.2.21".into(),
            ..HostViewState::default()
        };
        assert_eq!(listening.header_badge(), ("Hosting".into(), Tone::Ok));
        assert_eq!(listening.settings_summary(), "Listening on 192.0.2.21");
        assert_eq!(listening.tray_status(), "Hosting on 192.0.2.21");

        let streaming = HostViewState {
            session_client: Some("Office PC".into()),
            ..listening.clone()
        };
        assert_eq!(
            streaming.header_badge(),
            ("In use · Office PC".into(), Tone::Warn)
        );
        assert_eq!(streaming.settings_summary(), "Streaming to Office PC");
        assert_eq!(streaming.tray_status(), "Streaming to Office PC");

        let perms = HostViewState {
            permissions_missing: true,
            ..listening.clone()
        };
        assert_eq!(perms.header_badge(), ("Permissions".into(), Tone::Warn));
        assert_eq!(perms.settings_summary(), "Permissions needed");

        let no_encoder = HostViewState {
            error: Some(no_encoder(true)),
            ..listening.clone()
        };
        assert_eq!(
            no_encoder.header_badge(),
            ("Host error".into(), Tone::Error)
        );
        assert_eq!(no_encoder.tray_status(), "Hosting: problem");
        let (chip, tone, detail) = no_encoder.status_card();
        assert_eq!((chip, tone), ("PROBLEM", Tone::Error));
        assert!(detail.contains("NVIDIA GPU with driver 570"), "{detail}");

        let err = HostViewState {
            running: false,
            error: Some("UDP port 7420 is already in use".into()),
            ..listening
        };
        assert_eq!(err.header_badge(), ("Host error".into(), Tone::Error));
        assert_eq!(err.settings_summary(), "Problem");
        assert_eq!(err.status_card().0, "PROBLEM");
    }

    #[test]
    fn pin_and_countdown_format_readably() {
        let pin: Pin = "123456".parse().unwrap();
        assert_eq!(format_pin(&pin), "123 456");
        assert_eq!(format_countdown(120), "Expires in 2:00");
        assert_eq!(format_countdown(65), "Expires in 1:05");
        assert_eq!(format_countdown(9), "Expires in 0:09");
    }

    #[test]
    fn paired_client_rows_mark_active_client() {
        let fp1 = Fingerprint([1; 32]);
        let fp2 = Fingerprint([2; 32]);
        let clients = vec![
            PairedClient {
                name: "Office PC".into(),
                fingerprint: fp1,
                paired_at: 0,
                share_clipboard: true,
            },
            PairedClient {
                name: "MacBook".into(),
                fingerprint: fp2,
                paired_at: 0,
                share_clipboard: false,
            },
        ];
        let rows = paired_client_rows(&clients, Some(fp1));
        assert_eq!(rows.len(), 2);
        assert!(rows[0].connected);
        assert!(rows[0].share_clipboard);
        assert!(!rows[1].connected);
        assert!(!rows[1].share_clipboard);
    }
}
