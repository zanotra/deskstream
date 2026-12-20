use super::*;
use UiAction as A;

impl Frame<'_> {
    pub fn field(&mut self, y: f32, label: &str, placeholder: &str, field: Field) -> f32 {
        self.line(
            (self.x, y + 8.),
            self.room,
            label,
            Face::Medium,
            14.,
            self.p.fg,
        );
        self.input_box(
            Rect::new(self.x, y + 22., self.room, 36.),
            field,
            placeholder,
        );
        y + 58.
    }
    fn input_box(&mut self, r: Rect, field: Field, placeholder: &str) {
        let p = self.p;
        let disabled = self.s.page == Page::Pair && self.s.pairing;
        let hover = !disabled && self.hit(r, FocusId::Field(field.clone()));
        let edit = self.input.edit.as_ref().filter(|e| e.field == field);
        self.panel(
            r,
            9.,
            if edit.is_some() {
                p.focus
            } else if hover {
                p.selected_border
            } else {
                p.border_strong
            },
            p.field_surface,
        );
        let value = edit.map_or_else(|| field.value(self.s), |e| &e.text);
        let number = matches!(field, Field::Number(_));
        let face = if number { Face::Mono } else { Face::Regular };
        let ink = if disabled { p.muted_fg } else { p.fg };
        if value.is_empty() || edit.is_none() {
            let (t, c, font) = if value.is_empty() {
                (placeholder, p.placeholder, Face::Regular)
            } else {
                (value, ink, face)
            };
            let offset = if number {
                (r.w - 20. - self.text.width(font, 14., t)).max(0.)
            } else {
                0.
            };
            self.line((r.x + 10. + offset, r.cy()), r.w - 19., t, font, 14., c);
        }
        if let Some(edit) = edit {
            let start = self.text.field_start(edit, r);
            let cursor = start + self.text.width(face, 14., &value[..edit.cursor]);
            let anchor = (start + self.text.width(face, 14., &value[..edit.anchor]))
                .clamp(r.x + 9., r.right() - 9.);
            self.rect(
                Rect::new(
                    cursor.min(anchor),
                    r.cy() - 9.,
                    (anchor - cursor).abs(),
                    18.,
                ),
                0.,
                p.selection,
            );
            let skip = self.text.fit(face, 14., value, (r.x + 10. - start).max(0.));
            let x = start + self.text.width(face, 14., &value[..skip]);
            let end = self.text.fit(face, 14., &value[skip..], r.right() - 6. - x);
            self.line((x, r.cy()), r.w, &value[skip..skip + end], face, 14., ink);
            self.rect(Rect::new(cursor, r.cy() - 9., 1., 18.), 0., ink);
        }
    }
    pub fn settings(&mut self, mut y: f32) -> f32 {
        let s = self.s;
        let device = s.page == Page::Device;
        let (purpose, rows) = if device {
            (&s.device_purpose, &s.device_rows)
        } else {
            (&s.section_purpose, &s.section_rows)
        };
        if !purpose.is_empty() {
            y = self.paragraph(self.x, y, self.room, purpose, 14., self.p.muted_fg) + 16.;
        }
        y = self.notice(y, &s.page_notice);
        if device {
            y = self.field(y, "Nickname", &s.device_name, Field::Nickname);
        }
        self.rows(y, rows, device)
    }
    fn label(&mut self, y: f32, w: f32, label: &str, description: &str) -> f32 {
        let mut top = y;
        for line in self.text.wrap(Face::Medium, 14., label, w) {
            self.line((self.x, top + 8.), w, line, Face::Medium, 14., self.p.fg);
            top += 17.;
        }
        if !description.is_empty() {
            top += 2.;
            for line in self.text.wrap(Face::Regular, 12., description, w) {
                self.line(
                    (self.x, top + 7.),
                    w,
                    line,
                    Face::Regular,
                    12.,
                    self.p.muted_fg,
                );
                top += 14.;
            }
        }
        top.max(y + 32.)
    }
    pub fn toggle(
        &mut self,
        y: f32,
        label: &str,
        description: &str,
        checked: bool,
        action: A,
    ) -> f32 {
        let end = self.label(y, self.room - 52., label, description);
        let cy = (end + y) / 2.;
        let x = self.x + self.room - 36.;
        let p = self.p;
        let hover = self.hit(Rect::new(self.x, y, self.room, end - y), action);
        self.rect(
            Rect::new(x, cy - 10., 36., 20.),
            10.,
            if checked {
                p.primary
            } else if hover {
                p.border_strong
            } else {
                p.muted
            },
        );
        self.rect(
            Rect::new(x + if checked { 19. } else { 3. }, cy - 7., 14., 14.),
            7.,
            if checked { p.primary_fg } else { p.muted_fg },
        );
        end
    }
    pub fn rows(&mut self, mut y: f32, rows: &[SettingRow], separator: bool) -> f32 {
        for (i, row) in rows.iter().enumerate() {
            if separator || i > 0 {
                self.rule(y + 16.);
                y += 33.;
            }
            if row.control == Control::Toggle {
                y = self.toggle(
                    y,
                    &row.label,
                    &row.explanation,
                    row.checked,
                    A::SettingToggled(row.id.clone(), !row.checked),
                );
                continue;
            }
            let right = self.x + self.room;
            let reset = if row.overridden { 44. } else { 0. };
            let control_width = (self.room - reset - 142.).clamp(120., 200.);
            let (w, label_width) = match row.control {
                Control::Select => (control_width, self.room - reset - control_width - 12.),
                Control::Number => (116., self.room - reset - control_width - 12.),
                _ => (0., self.room - reset),
            };
            let start = y;
            y = self.label(y, label_width, &row.label, &row.explanation);
            let top = (start + y) / 2. - 16.;
            if row.overridden {
                self.tool(
                    right - w - 40.,
                    top,
                    Glyph::Undo,
                    A::SettingReset(row.id.clone()),
                );
            }
            if row.control == Control::Number {
                self.input_box(
                    Rect::new(right - w, top, 76., 32.),
                    Field::Number(row.id.clone()),
                    &row.placeholder,
                );
                self.line(
                    (right - 32., top + 16.),
                    36.,
                    &row.unit,
                    Face::Regular,
                    12.,
                    self.p.muted_fg,
                );
                continue;
            }
            let r = if row.control == Control::Choice {
                y += 10.;
                let segment = (self.room - 6. - 2. * (row.options.len() as f32 - 1.))
                    / row.options.len().max(1) as f32;
                if row
                    .options
                    .iter()
                    .all(|t| self.text.width(Face::Medium, 14., t) + 16. <= segment)
                {
                    self.segmented(row, y, segment);
                    y += 34.;
                    continue;
                }
                y += 32.;
                Rect::new(self.x, y - 32., self.room, 32.)
            } else {
                Rect::new(right - w, top, w, 32.)
            };
            y = self.select(row, r, y);
        }
        y
    }
    fn segmented(&mut self, row: &SettingRow, y: f32, w: f32) {
        let p = self.p;
        self.panel(
            Rect::new(self.x, y, self.room, 34.),
            10.,
            p.border_strong,
            p.field_surface,
        );
        for (i, t) in row.options.iter().enumerate() {
            let r = Rect::new(self.x + 3. + i as f32 * (w + 2.), y + 3., w, 28.);
            let hover = self.hit(r, A::SettingChosen(row.id.clone(), i as i32));
            let selected = i as i32 == row.chosen;
            if selected {
                self.panel(r, 7., p.border_strong, p.muted);
            } else if hover {
                self.rect(r, 7., p.card);
            }
            self.center(
                r,
                t,
                if selected {
                    Face::Medium
                } else {
                    Face::Regular
                },
                14.,
                if selected || hover { p.fg } else { p.muted_fg },
            );
        }
    }
    fn select(&mut self, row: &SettingRow, r: Rect, y: f32) -> f32 {
        let p = self.p;
        let hover = self.hit(r, FocusId::Select(row.id.clone()));
        let open = self.s.open_select == row.id;
        self.panel(
            r,
            9.,
            if open {
                p.focus
            } else if hover {
                p.selected_border
            } else {
                p.border_strong
            },
            p.field_surface,
        );
        let value = if row.control == Control::Choice {
            row.options
                .get(row.chosen as usize)
                .map_or("", String::as_str)
        } else {
            &row.value
        };
        self.line(
            (r.x + 12., r.cy()),
            r.w - 42.,
            value,
            Face::Regular,
            14.,
            if self.s.page == Page::Device && !row.overridden {
                p.muted_fg
            } else {
                p.fg
            },
        );
        self.icon(Glyph::Down, r.right() - 24., r.cy(), 16., p.muted_fg);
        if !open {
            return y;
        }
        let h = 8. + 32. * row.options.len() as f32;
        self.panel(
            Rect::new(self.x, y + 10., self.room, h),
            10.,
            p.border_strong,
            p.card,
        );
        for (i, t) in row.options.iter().enumerate() {
            let r = Rect::new(self.x + 4., y + 14. + i as f32 * 32., self.room - 8., 32.);
            if self.hit(r, A::SettingChosen(row.id.clone(), i as i32)) {
                self.rect(r, 7., p.muted);
            }
            if i as i32 == row.chosen {
                self.icon(Glyph::Check, r.x + 8., r.cy(), 16., p.fg);
            }
            self.line((r.x + 32., r.cy()), r.w - 40., t, Face::Regular, 14., p.fg);
        }
        y + 10. + h
    }
}
