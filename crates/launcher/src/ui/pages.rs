use super::*;
use crate::chrome::Bar;
use UiAction as A;

/// Room at the title bar's left for the buttons macOS draws in it.
const MAC_BUTTONS: f32 = 76.;
/// Room at its right for the minimise and close buttons drawn here everywhere else.
const DRAWN_BUTTONS: f32 = 92.;

impl Frame<'_> {
    pub fn page(&mut self) -> f32 {
        let s = self.s;
        let top = 46. - self.input.scroll;
        let end = match s.page {
            Page::Hosts => self.hosts(top),
            Page::Pair => self.pair(top + 4.),
            Page::Settings => self.index(top),
            Page::Section | Page::Device => self.settings(top),
            Page::Host => self.host(top),
            Page::Setup => self.setup(top),
        };
        end - top + 18.
    }
    pub fn chrome(&mut self, max_scroll: f32) -> Bar {
        let s = self.s;
        let p = self.p;
        self.fixed = true;
        if max_scroll > 0. {
            let height = self.bottom - 40.;
            let thumb = (height * height / (height + max_scroll)).max(24.);
            let y = 40. + self.input.scroll / max_scroll * (height - thumb);
            let hover = self.hit(Rect::new(self.w - 10., y, 10., thumb), FocusId::Thumb);
            self.rect(
                Rect::new(self.w - 6., y, 3., thumb),
                1.5,
                if hover { p.muted_fg } else { p.border_strong },
            );
        }
        if self.bottom < self.h {
            self.rect(Rect::new(0., self.bottom, self.w, 56.), 0., p.bg);
            if s.page != Page::Hosts || !s.hosts.is_empty() {
                self.rect(
                    Rect::new(self.x - 16., self.bottom, self.room + 32., 1.),
                    0.,
                    p.border,
                );
            }
            let y = self.bottom + 12.;
            let right = self.x + self.room;
            if s.page == Page::Setup {
                if s.setup_step == SetupStep::Ready {
                    self.button(right, y, "Done", Glyph::None, Style::Primary, A::SetupDone);
                } else {
                    let label = if s.setup_first_run {
                        "Skip hosting"
                    } else {
                        "Cancel"
                    };
                    let w = self.button_width(label, Glyph::None);
                    self.button(
                        self.x + w,
                        y,
                        label,
                        Glyph::None,
                        Style::Normal,
                        A::SetupSkipHosting,
                    );
                    let style = if s.perm_screen_recording && s.perm_accessibility {
                        Style::Primary
                    } else {
                        Style::Disabled
                    };
                    self.button(
                        right,
                        y,
                        "Continue",
                        Glyph::None,
                        style,
                        A::SetupPermissionsContinue,
                    );
                }
            } else {
                let x = self.update_badge(y);
                self.line(
                    (x, y + 16.),
                    100.,
                    &format!("v{}", s.version),
                    Face::Regular,
                    12.,
                    p.muted_fg,
                );
                if s.page == Page::Settings {
                    self.button(
                        right,
                        y,
                        "Open settings file",
                        Glyph::External,
                        Style::Normal,
                        A::OpenSettingsFile,
                    );
                }
            }
        }
        let body = self.hits.len();
        let bar = self.title();
        self.hits.rotate_left(body);
        if let Some((id, last)) = &self.input.popup {
            // Beside its anchor as drawn in this frame, or where it last was once it is gone.
            let anchor = self
                .hits
                .iter()
                .find(|h| h.id == *id)
                .map_or(*last, |h| h.rect);
            self.update_popup(anchor);
        }
        if self.input.keyboard
            && let Some(hit) = self
                .hits
                .iter()
                .find(|h| Some(&h.id) == self.input.focus.as_ref())
            && (hit.fixed || hit.rect.y >= 40. && hit.rect.y + hit.rect.h <= self.bottom)
            && let Some(path) = widgets::rounded(
                hit.rect.x - 1.,
                hit.rect.y - 1.,
                hit.rect.w + 2.,
                hit.rect.h + 2.,
                8.,
            )
        {
            self.pixels.stroke_path(
                &path,
                &icons::paint(p.focus),
                &tiny_skia::Stroke {
                    width: 2.,
                    ..Default::default()
                },
                tiny_skia::Transform::from_scale(self.scale, self.scale),
                None,
            );
        }
        bar
    }
    fn title(&mut self) -> Bar {
        let s = self.s;
        let p = self.p;
        self.rect(Rect::new(0., 0., self.w, 40.), 0., p.bg);
        let title = match s.page {
            Page::Hosts => None,
            Page::Pair => Some("Pair a device"),
            Page::Settings => Some("Settings"),
            Page::Section => Some(s.section_title.as_str()),
            Page::Device => Some(s.device_title.as_str()),
            Page::Host => Some("Host"),
            Page::Setup => (s.setup_step == SetupStep::Permissions).then_some("Permissions"),
        };
        let ink = if s.window_active { p.fg } else { p.placeholder };
        let left = if s.is_macos { MAC_BUTTONS } else { 0. };
        let buttons = if s.is_macos { 0. } else { DRAWN_BUTTONS };
        let mut right = self.w - buttons - 14.;
        if s.page == Page::Hosts {
            right -= 32.;
            self.tool(right, 4., Glyph::Settings, A::OpenSettings);
            if !s.hosts.is_empty() {
                right -= 34.;
                self.tool(right, 4., Glyph::Plus, FocusId::OpenPair);
            }
            if !s.host_badge.is_empty() {
                let w = (self.text.width(Face::SemiBold, 12., &s.host_badge) + 29.)
                    .min((right - left - 46.).max(32.));
                right -= w + 2.;
                let r = Rect::new(right, 7., w, 26.);
                let (c, border, bg) = self.tones(s.host_badge_tone);
                let hover = self.hit(r, A::OpenHost);
                self.panel(r, 8., if hover { c } else { border }, bg);
                self.rect(Rect::new(right + 8., 17., 6., 6.), 3., c);
                self.line(
                    (right + 20., 20.),
                    w - 25.,
                    &s.host_badge,
                    Face::SemiBold,
                    12.,
                    c,
                );
            }
        }
        if let Some(title) = title {
            self.tool(left + 4., 4., Glyph::Back, FocusId::Back);
            self.line(
                (left + 44., 20.),
                right - left - 48.,
                title,
                Face::SemiBold,
                13.,
                ink,
            );
        } else {
            self.rect(Rect::new(left + 12., 10., 20., 20.), 5., p.chip_surface);
            self.path(icons::MARK, (left + 12., 10.), 20. / 64., 8., p.fg, 0.);
            self.rect(Rect::new(left + 19.5, 17.5, 5., 5.), 1.25, p.ok);
        }
        if !s.is_macos {
            self.window_buttons(ink);
        }
        let bar = Bar {
            height: 40.,
            drag_from: if title.is_some() { left + 44. } else { 0. },
            drag_to: right,
        };
        self.hit(
            Rect::new(bar.drag_from, 0., right - bar.drag_from, 40.),
            FocusId::Drag,
        );
        if title.is_some() && left > 0. {
            self.hit(Rect::new(0., 0., left, 40.), FocusId::Drag);
        }
        bar
    }
    fn window_buttons(&mut self, ink: Color) {
        let p = self.p;
        for close in [false, true] {
            let x = self.w - if close { 46. } else { 92. };
            let r = Rect::new(x, 0., 46., 40.);
            let hover = self.hit(r, if close { A::CloseWindow } else { A::Minimize });
            if hover {
                self.rect(r, 0., if close { 0xc42b1c } else { p.muted });
            }
            self.path(
                if close {
                    "M0.5 0.5l9 9M9.5 0.5l-9 9"
                } else {
                    "M0 5.5H10"
                },
                (x + 18., 15.),
                1.,
                1.,
                if close && hover { 0xffffff } else { ink },
                0.,
            );
        }
    }

    fn hosts(&mut self, y: f32) -> f32 {
        let s = self.s;
        let p = self.p;
        let mut y = self.notice(y, &s.notice);
        if s.hosts.is_empty() {
            let mid = self.w / 2.;
            y += ((self.bottom - 46. - 236.) / 2.).max(0.);
            self.panel(Rect::new(mid - 76., y, 152., 76.), 14., p.border, p.card);
            self.icon(Glyph::Laptop, mid - 56., y + 38., 32., p.muted_fg);
            self.icon(Glyph::Monitor, mid + 24., y + 38., 32., p.muted_fg);
            self.path(
                "M4.5 2h3M12.5 2h3M20.5 2h3M28.5 2h3M36.5 2h3",
                (mid - 22., y + 36.),
                1.,
                1.5,
                p.selected_border,
                0.,
            );
            self.center(
                Rect::new(self.x, y + 94., self.room, 20.),
                "No devices yet",
                Face::SemiBold,
                16.,
                p.fg,
            );
            y += 126.;
            for line in self.text.wrap(
                Face::Regular,
                14.,
                "Pair a device running DeskStream to stream its screen here. You'll need its \
                 address and the PIN it shows.",
                self.room - 32.,
            ) {
                self.center(
                    Rect::new(self.x, y, self.room, 18.),
                    line,
                    Face::Regular,
                    14.,
                    p.muted_fg,
                );
                y += 18.;
            }
            let w = self.button_width("Pair a device", Glyph::Plus);
            self.button(
                mid + w / 2.,
                y + 20.,
                "Pair a device",
                Glyph::Plus,
                Style::Primary,
                FocusId::OpenPair,
            );
            return y + 52.;
        }
        for (i, row) in s.hosts.iter().enumerate() {
            y = self.card(i, row, y) + 8.;
        }
        y
    }
    fn card(&mut self, i: usize, row: &HostRow, y: f32) -> f32 {
        let p = self.p;
        let selected = self.s.selected == i as i32;
        let confirm = selected && self.s.confirming_forget;
        let x = self.x + 10.;
        let w = self.room - 20.;
        let right = x + w;
        let action_w = if row.action.is_empty() {
            0.
        } else {
            self.button_width(&row.action, row.action_glyph) + 8.
        };
        let actions = 72. + action_w;
        let facts = [
            (&row.footnote, Face::Regular, 0.),
            (&row.format, Face::Mono, 0.),
            (&row.overrides, Face::Regular, 16.),
        ];
        let stacked = selected
            && facts
                .iter()
                .any(|(t, f, pad)| self.text.width(*f, 12., t) + pad + actions + 8. > w);
        let facts_h = 17. * facts.iter().filter(|(t, _, _)| !t.is_empty()).count() as f32 - 2.;
        let prompt = if confirm {
            format!(
                "Forget {}? Connecting again will need a new PIN from the device.",
                row.name
            )
        } else {
            String::new()
        };
        let extra = if !selected {
            0.
        } else if confirm {
            63. + self.text.wrap(Face::Regular, 12., &prompt, w).len() as f32 * 16.
        } else if stacked {
            63. + facts_h
        } else {
            21. + facts_h.max(32.)
        };
        let r = Rect::new(x - 14., y, w + 28., 56. + extra);
        let hover = self.hit(r, FocusId::Card(i));
        self.panel(
            r,
            14.,
            if selected {
                p.selected_border
            } else if hover {
                p.border_strong
            } else {
                p.border
            },
            p.card,
        );
        self.icon(
            row.machine,
            x,
            y + 28.,
            20.,
            if selected { p.fg } else { p.muted_fg },
        );
        let mut end = right;
        let ink = self.tones(row.tone).0;
        if row.status.is_empty() {
            let reading = if row.reading < 100. {
                format!("{:.1}", row.reading)
            } else {
                format!("{:.0}", row.reading)
            };
            let width = self.text.width(Face::MonoSemiBold, 18., &reading);
            self.line(
                (right - 17., y + 28.),
                18.,
                "ms",
                Face::Regular,
                12.,
                p.muted_fg,
            );
            self.line(
                (right - 21. - width, y + 28.),
                width + 1.,
                &reading,
                Face::MonoSemiBold,
                18.,
                ink,
            );
            end -= width.max(46.) + 21.;
        } else {
            end -= self.chip_width(&row.status, row.glyph);
            self.chip(end, y + 28., &row.status, row.glyph, row.tone);
        }
        if !row.history.is_empty() {
            end -= 66.;
            self.path(&row.history, (end, y + 18.), 1., 1.5, ink, 0.);
        }
        let room = end - x - 44.;
        self.line(
            (x + 32., y + 20.),
            room,
            &row.name,
            Face::SemiBold,
            14.,
            p.fg,
        );
        self.line(
            (x + 32., y + 36.),
            room,
            &row.detail,
            if row.detail == row.address {
                Face::Mono
            } else {
                Face::Regular
            },
            12.,
            p.muted_fg,
        );
        if selected {
            self.rect(Rect::new(x, y + 54., w, 1.), 0., p.border);
            let by = y + r.h - 44.;
            if confirm {
                self.paragraph(x, y + 65., w, &prompt, 12., p.muted_fg);
                let left = self.button(
                    right,
                    by,
                    "Forget",
                    Glyph::Trash,
                    Style::Danger,
                    A::Forget(i),
                );
                self.button(
                    left - 8.,
                    by,
                    "Cancel",
                    Glyph::None,
                    Style::Normal,
                    FocusId::ConfirmForget(false),
                );
            } else {
                let mut top = y + 65.;
                for (t, f, pad) in facts {
                    if t.is_empty() {
                        continue;
                    }
                    let color = if pad > 0. { p.fg } else { p.muted_fg };
                    if pad > 0. {
                        self.icon(Glyph::Sliders, x, top + 7., 12., color);
                    }
                    self.line((x + pad, top + 7.), w - pad, t, f, 12., color);
                    top += 17.;
                }
                self.tool(
                    right - actions,
                    by,
                    Glyph::Sliders,
                    A::OpenDeviceSettings(i),
                );
                self.tool(
                    right - actions + 40.,
                    by,
                    Glyph::Trash,
                    FocusId::ConfirmForget(true),
                );
                if action_w > 0. {
                    let style = if !row.can_act {
                        Style::Disabled
                    } else if row.action_primary {
                        Style::Primary
                    } else {
                        Style::Normal
                    };
                    self.button(right, by, &row.action, row.action_glyph, style, A::Act(i));
                }
            }
        }
        y + r.h
    }
    fn pair(&mut self, y: f32) -> f32 {
        let s = self.s;
        let y = self.paragraph(
            self.x,
            y,
            self.room,
            "On the device, open Host in DeskStream and choose Pair a device. It shows a \
             six-digit PIN for two minutes.",
            14.,
            self.p.muted_fg,
        );
        let y = self.field(
            y + 16.,
            "Address",
            "192.168.1.20 or macbook.local",
            Field::Address,
        );
        let y = self.field(y + 16., "PIN", "123 456", Field::Pin);
        let y = self.notice(y + 16., &s.pair_error);
        let (t, g) = if s.pairing {
            ("Pairing…", Glyph::Loader)
        } else {
            ("Pair", Glyph::Link)
        };
        let style = if s.pairing || s.pair_address.is_empty() || s.pair_pin.is_empty() {
            Style::Disabled
        } else {
            Style::Primary
        };
        self.button(self.x + self.room, y, t, g, style, FocusId::SubmitPair);
        y + 32.
    }
    fn index(&mut self, y: f32) -> f32 {
        let mut y = self.notice(y, &self.s.page_notice);
        let p = self.p;
        for (i, section) in self.s.sections.iter().enumerate() {
            let r = Rect::new(self.x - 8., y, self.room + 16., 56.);
            if self.hit(r, A::OpenSection(i)) {
                self.rect(r, 10., p.card);
            }
            self.line(
                (self.x + 4., y + 19.),
                self.room - 32.,
                &section.title,
                Face::Medium,
                14.,
                p.fg,
            );
            self.line(
                (self.x + 4., y + 37.),
                self.room - 32.,
                &section.summary,
                Face::Regular,
                12.,
                p.muted_fg,
            );
            self.icon(Glyph::Forward, r.right() - 28., r.cy(), 16., p.muted_fg);
            y += 57.;
        }
        y
    }
}
