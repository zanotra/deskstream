use super::*;
use UiAction as A;

impl Frame<'_> {
    pub fn host(&mut self, y: f32) -> f32 {
        let s = self.s;
        let p = self.p;
        let y = self.notice(y, &s.host_notice);
        let mut y = self.toggle(
            y,
            "Allow connections to this device",
            "Share this computer's screen, sound and input with paired devices.",
            s.host_enabled,
            A::HostToggled(!s.host_enabled),
        );
        if s.host_enabled {
            y = self.status(y + 16., false);
        }
        if s.host_enabled || !s.paired_clients.is_empty() {
            self.line(
                (self.x, y + 25.),
                self.room,
                "Paired devices",
                Face::SemiBold,
                14.,
                p.fg,
            );
            self.line(
                (self.x, y + 48.),
                self.room,
                "Devices allowed to connect to this computer.",
                Face::Regular,
                12.,
                p.muted_fg,
            );
            y += 56.;
            if s.paired_clients.is_empty() {
                y = self.paragraph(
                    self.x,
                    y + 8.,
                    self.room,
                    "No devices paired with this computer yet.",
                    13.,
                    p.muted_fg,
                );
            }
            for (i, client) in s.paired_clients.iter().enumerate() {
                y = self.client(y + 8., i, client);
            }
        }
        if !s.host_enabled {
            return y;
        }
        self.rule(y + 16.);
        y = self.field(
            y + 33.,
            "Device name",
            &s.host_default_name,
            Field::HostName,
        );
        y = self.rows(y, &s.host_rows, true);
        if s.is_macos {
            self.rule(y + 16.);
            y += 33.;
            let granted = s.perm_screen_recording && s.perm_accessibility;
            let (label, icon, tone) = if granted {
                ("ALL GRANTED", Glyph::Check, Tone::Ok)
            } else {
                ("ACTION NEEDED", Glyph::Alert, Tone::Warn)
            };
            let left = self.button(
                self.x + self.room,
                y,
                "Review",
                Glyph::None,
                Style::Normal,
                A::OpenPermissions,
            );
            self.line(
                (self.x, y + 10.),
                148.,
                "macOS permissions",
                Face::SemiBold,
                14.,
                p.fg,
            );
            let narrow = self.x + 145. + self.chip_width(label, icon) > left - 8.;
            self.chip(
                if narrow { self.x } else { self.x + 144. },
                y + if narrow { 38. } else { 10. },
                label,
                icon,
                tone,
            );
            y = self.paragraph(
                self.x,
                y + if narrow { 54. } else { 24. },
                left - self.x - 10.,
                "Screen Recording and Accessibility for sharing this Mac.",
                12.,
                p.muted_fg,
            );
        }
        y
    }
    fn client(&mut self, y: f32, i: usize, client: &PairedClientRow) -> f32 {
        let p = self.p;
        let x = self.x + 14.;
        let right = self.x + self.room - 14.;
        let confirm = self.s.confirming_unpair == i as i32;
        let stacked = !confirm && self.room < 400.;
        let h = if confirm || stacked { 102. } else { 60. };
        self.panel(Rect::new(self.x, y, self.room, h), 12., p.border, p.card);
        let end = if confirm {
            let left = self.button(
                right,
                y + 58.,
                "Unpair",
                Glyph::None,
                Style::Danger,
                A::HostClientUnpair(i),
            );
            let left = self.button(
                left - 8.,
                y + 58.,
                "Cancel",
                Glyph::None,
                Style::Normal,
                FocusId::ConfirmUnpair(-1),
            );
            self.line(
                (x, y + 74.),
                left - x - 8.,
                &format!("Unpair {}?", client.name),
                Face::Regular,
                13.,
                p.muted_fg,
            );
            right
        } else {
            let top = if stacked { y + 58. } else { y + 14. };
            let label = if client.share_clipboard {
                "Clipboard on"
            } else {
                "Clipboard off"
            };
            let left = self.button(
                right - 40.,
                top,
                label,
                Glyph::None,
                Style::Normal,
                A::HostClientClipboard(i, !client.share_clipboard),
            );
            self.tool(
                right - 32.,
                top,
                Glyph::Trash,
                FocusId::ConfirmUnpair(i as i32),
            );
            if stacked { right } else { left - 10. }
        };
        let mut name_w = end - x;
        if client.connected {
            name_w -= self.chip_width("CONNECTED", Glyph::Cast) + 8.;
            let pos = x
                + self
                    .text
                    .width(Face::SemiBold, 14., &client.name)
                    .min(name_w)
                + 8.;
            self.chip(pos, y + 21., "CONNECTED", Glyph::Cast, Tone::Warn);
        }
        self.line(
            (x, y + 21.),
            name_w,
            &client.name,
            Face::SemiBold,
            14.,
            p.fg,
        );
        self.line(
            (x, y + 39.),
            end - x,
            &client.fingerprint,
            Face::Mono,
            12.,
            p.muted_fg,
        );
        y + h
    }
    fn status(&mut self, y: f32, setup: bool) -> f32 {
        let s = self.s;
        let p = self.p;
        let x = self.x + 14.;
        let right = self.x + self.room - 14.;
        let show_address = s.host_running && !s.host_address.is_empty();
        let disconnect = !setup && !s.host_session_client.is_empty();
        let detail = if setup && s.host_running {
            ""
        } else {
            &s.host_detail
        };
        let width = right - x - if disconnect { 120. } else { 0. };
        let lines = self.text.wrap(Face::Regular, 13., detail, width);
        let mut h = 48.
            + if lines.is_empty() {
                0.
            } else {
                4. + 17. * lines.len() as f32
            };
        if show_address {
            h += 48.;
        }
        if !s.host_pin.is_empty() {
            h += 100.;
        } else if s.host_running {
            h += 44.;
        }
        self.panel(Rect::new(self.x, y, self.room, h), 14., p.border, p.card);
        let icon = match s.host_status_tone {
            Tone::Neutral => Glyph::Loader,
            Tone::Ok => Glyph::Wifi,
            Tone::Warn => Glyph::Cast,
            Tone::Error => Glyph::Alert,
        };
        self.chip(x, y + 24., &s.host_status, icon, s.host_status_tone);
        if disconnect {
            self.button(
                right,
                y + 18.,
                "Disconnect",
                Glyph::None,
                Style::Normal,
                A::HostDisconnect,
            );
        }
        let mut top = y + 34.;
        if !lines.is_empty() {
            top = self.paragraph(x, top + 4., width, detail, 13., p.muted_fg);
        }
        if show_address {
            let (t, g) = if s.host_copied {
                ("Copied", Glyph::Check)
            } else {
                ("Copy", Glyph::Copy)
            };
            let left = self.button(right, top + 14., t, g, Style::Normal, A::HostCopyAddress);
            self.line(
                (x, top + 20.),
                left - x - 8.,
                "Address",
                Face::Regular,
                12.,
                p.muted_fg,
            );
            self.line(
                (x, top + 38.),
                left - x - 8.,
                &s.host_address,
                Face::MonoSemiBold,
                14.,
                p.fg,
            );
            top += 48.;
        }
        if !s.host_pin.is_empty() {
            self.panel(
                Rect::new(x, top + 12., right - x, 88.),
                10.,
                p.selected_border,
                p.bg,
            );
            self.line(
                (x + 12., top + 32.),
                160.,
                "Pairing PIN",
                Face::Regular,
                12.,
                p.muted_fg,
            );
            self.line(
                (x + 12., top + 56.),
                160.,
                &s.host_pin,
                Face::MonoSemiBold,
                22.,
                p.fg,
            );
            self.line(
                (x + 12., top + 80.),
                170.,
                &s.host_pin_countdown,
                Face::Regular,
                12.,
                p.muted_fg,
            );
            if !setup {
                self.button(
                    right - 12.,
                    top + 40.,
                    "Cancel",
                    Glyph::None,
                    Style::Normal,
                    A::HostCancelPair,
                );
            }
        } else if s.host_running {
            self.button(
                right,
                top + 12.,
                if setup { "New PIN" } else { "Pair a device" },
                Glyph::Plus,
                Style::Primary,
                A::HostPair,
            );
        }
        y + h
    }
    fn dots(&mut self, y: f32, step: usize) {
        let total = if self.s.is_macos { 3 } else { 2 };
        let mut x = self.w / 2. - 6. * total as f32 - 3.;
        for i in 0..total {
            let w = if i == step { 18. } else { 6. };
            self.rect(
                Rect::new(x, y, w, 6.),
                3.,
                if i == step {
                    self.p.primary
                } else {
                    self.p.border_strong
                },
            );
            x += w + 6.;
        }
    }
    pub fn setup(&mut self, y: f32) -> f32 {
        let s = self.s;
        let p = self.p;
        let mut y = self.notice(y, &s.page_notice);
        let noun = &s.setup_device_noun;
        match s.setup_step {
            SetupStep::Role => {
                y += ((self.bottom - 46. - 252.) / 2.).max(12.);
                self.dots(y, 0);
                self.center(
                    Rect::new(self.x, y + 21., self.room, 22.),
                    &format!("How will you use this {noun}?"),
                    Face::SemiBold,
                    18.,
                    p.fg,
                );
                self.center(
                    Rect::new(self.x, y + 48., self.room, 18.),
                    "You can change this anytime in Settings.",
                    Face::Regular,
                    13.,
                    p.muted_fg,
                );
                y += 82.;
                for (share, title, t, icon) in [
                    (
                        false,
                        "Connect to other devices",
                        "View and control another Mac or PC from here. Hosting stays off.",
                        Glyph::Monitor,
                    ),
                    (
                        true,
                        &format!("Share this {noun} too"),
                        "Accept connections here as well as connecting to other devices.",
                        Glyph::Cast,
                    ),
                ] {
                    let x = self.x + 4.;
                    let w = self.room - 124.;
                    let h = 48. + self.text.wrap(Face::Regular, 13., t, w).len() as f32 * 17.;
                    let r = Rect::new(x, y, self.room - 8., h);
                    let hover = self.hit(r, A::SetupChooseRole(share));
                    self.panel(
                        r,
                        14.,
                        if hover { p.selected_border } else { p.border },
                        p.card,
                    );
                    self.panel(
                        Rect::new(x + 14., r.cy() - 20., 40., 40.),
                        10.,
                        p.border,
                        p.bg,
                    );
                    self.icon(icon, x + 24., r.cy(), 20., p.muted_fg);
                    self.icon(Glyph::Forward, r.right() - 30., r.cy(), 16., p.muted_fg);
                    self.line((x + 68., y + 22.), w, title, Face::SemiBold, 14., p.fg);
                    self.paragraph(x + 68., y + 34., w, t, 13., p.muted_fg);
                    y += h + 10.;
                }
                y
            }
            SetupStep::Permissions => {
                if s.setup_first_run {
                    self.dots(y + 4., 1);
                    y += 22.;
                }
                self.line(
                    (self.x, y + 10.),
                    self.room,
                    "Allow macOS permissions",
                    Face::SemiBold,
                    16.,
                    p.fg,
                );
                y = self.paragraph(
                    self.x,
                    y + 24.,
                    self.room,
                    "deskstream needs these to share this Mac's screen, sound and input.",
                    13.,
                    p.muted_fg,
                );
                y = self.permission(
                    y + 12.,
                    "Screen & System Audio Recording",
                    "Captures the screen and Mac audio. macOS asks to quit and reopen deskstream \
                     after switching this on. Setup picks up right here.",
                    s.perm_screen_recording,
                    Some(A::SetupOpenScreenRecording),
                );
                y = self.permission(
                    y + 12.,
                    "Accessibility",
                    "Lets paired devices move the pointer and type on this Mac. Updates here \
                     automatically once switched on.",
                    s.perm_accessibility,
                    Some(A::SetupOpenAccessibility),
                );
                self.permission(
                    y + 12.,
                    "PC microphone to Mac (BlackHole)",
                    "Only needed to send a PC's microphone to this Mac. Mac audio \
                     to PC already works.",
                    s.perm_blackhole,
                    None,
                )
            }
            SetupStep::Ready => {
                self.dots(y + 8., if s.is_macos { 2 } else { 1 });
                self.line(
                    (self.x, y + 38.),
                    self.room,
                    &format!("This {noun} is ready to share"),
                    Face::SemiBold,
                    16.,
                    p.fg,
                );
                let text = if s.is_macos {
                    "Enter this address and PIN on your other device."
                } else {
                    "Enter this address and PIN on your other device. Allow deskstream if \
                     Windows Firewall asks."
                };
                y = self.paragraph(self.x, y + 54., self.room, text, 13., p.muted_fg);
                self.status(y + 14., true)
            }
        }
    }
    fn permission(
        &mut self,
        y: f32,
        title: &str,
        t: &str,
        granted: bool,
        action: Option<A>,
    ) -> f32 {
        let p = self.p;
        let (label, glyph, tone) = match (granted, action.is_some()) {
            (true, true) => ("ALLOWED", Glyph::Check, Tone::Ok),
            (true, false) => ("INSTALLED", Glyph::Check, Tone::Ok),
            (false, true) => ("REQUIRED", Glyph::Alert, Tone::Warn),
            (false, false) => ("OPTIONAL", Glyph::None, Tone::Neutral),
        };
        let w = self.room - 28.;
        let x = self.x + 14.;
        let chip = self.chip_width(label, glyph);
        let offset = if self.text.width(Face::SemiBold, 14., title) + chip + 8. > w {
            26.
        } else {
            0.
        };
        let h = 56.
            + offset
            + 17. * self.text.wrap(Face::Regular, 13., t, w).len() as f32
            + if action.is_some() && !granted {
                42.
            } else {
                0.
            };
        self.panel(Rect::new(self.x, y, self.room, h), 14., p.border, p.card);
        self.line((x, y + 24.), w, title, Face::SemiBold, 14., p.fg);
        self.chip(
            if offset > 0. { x } else { x + w - chip },
            y + 24. + offset,
            label,
            glyph,
            tone,
        );
        self.paragraph(x, y + 42. + offset, w, t, 13., p.muted_fg);
        if let Some(action) = action
            && !granted
        {
            self.button(
                x + w,
                y + h - 46.,
                "Open System Settings",
                Glyph::External,
                Style::Normal,
                action,
            );
        }
        y + h
    }
}
