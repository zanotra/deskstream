use super::{Face, Key, Rect, TextEngine, UiAction, ViewState};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Field {
    Address,
    Pin,
    Nickname,
    HostName,
    Number(String),
}

impl Field {
    pub fn value<'a>(&self, s: &'a ViewState) -> &'a str {
        match self {
            Self::Address => &s.pair_address,
            Self::Pin => &s.pair_pin,
            Self::Nickname => &s.device_nickname,
            Self::HostName => &s.host_name,
            Self::Number(id) => match s.page {
                super::Page::Host => &s.host_rows,
                super::Page::Device => &s.device_rows,
                _ => &s.section_rows,
            }
            .iter()
            .find(|row| row.id == *id)
            .map_or("", |row| &row.value),
        }
    }
}

pub(super) struct TextEditState {
    pub field: Field,
    pub text: String,
    pub cursor: usize,
    pub anchor: usize,
    changed: bool,
}

impl TextEditState {
    pub fn new(field: Field, s: &ViewState) -> Self {
        let text = field.value(s).to_owned();
        let cursor = text.len();
        Self {
            field,
            text,
            cursor,
            anchor: cursor,
            changed: false,
        }
    }
    pub fn selection(&self) -> std::ops::Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }
    pub fn replace(&mut self, input: &str) {
        let mut input = input.to_owned();
        input.retain(|c| !c.is_control());
        let range = self.selection();
        // Limit clipboard input before shaping a single line.
        let room = 4096usize.saturating_sub(self.text.len() - range.len());
        input.truncate(input.floor_char_boundary(room.min(input.len())));
        self.cursor = range.start + input.len();
        self.anchor = self.cursor;
        self.text.replace_range(range, &input);
        self.changed = true;
    }

    pub fn key(&mut self, key: Key, shift: bool, command: bool, actions: &mut Vec<UiAction>) {
        let range = self.selection();
        let previous = self.text.floor_char_boundary(self.cursor.saturating_sub(1));
        let next = self.text.ceil_char_boundary(self.cursor + 1);
        self.cursor = match key {
            Key::A if command => {
                self.anchor = 0;
                self.cursor = self.text.len();
                return;
            }
            Key::C | Key::X if command => {
                if !range.is_empty() {
                    actions.push(UiAction::CopyText(self.text[range].to_owned()));
                    if key == Key::X {
                        self.replace("");
                    }
                }
                return;
            }
            Key::V if command => {
                actions.push(UiAction::RequestPaste);
                return;
            }
            Key::Home => 0,
            Key::End => self.text.len(),
            Key::Left if !shift && !range.is_empty() => range.start,
            Key::Right if !shift && !range.is_empty() => range.end,
            Key::Left => previous,
            Key::Right => next,
            Key::Backspace | Key::Delete => {
                if range.is_empty() {
                    self.anchor = if key == Key::Backspace {
                        previous
                    } else {
                        next
                    };
                }
                if self.cursor != self.anchor {
                    self.replace("");
                }
                return;
            }
            _ => return,
        };
        if !shift {
            self.anchor = self.cursor;
        }
    }
    pub fn update(&self, s: &mut ViewState, actions: &mut Vec<UiAction>) {
        match &self.field {
            Field::Address => s.pair_address.clone_from(&self.text),
            Field::Pin => s.pair_pin.clone_from(&self.text),
            Field::Number(id) => {
                actions.push(UiAction::SettingTyped(id.clone(), self.text.clone()))
            }
            _ => {}
        }
    }
    pub fn submit(&mut self, actions: &mut Vec<UiAction>) {
        if !self.changed {
            return;
        }
        self.changed = false;
        actions.push(match &self.field {
            Field::Nickname => UiAction::NicknameEntered(self.text.clone()),
            Field::HostName => UiAction::HostNameEntered(self.text.clone()),
            Field::Number(id) => UiAction::SettingEntered(id.clone(), self.text.clone()),
            _ => return,
        });
    }

    pub fn field_start(&self, text: &mut TextEngine, rect: Rect) -> f32 {
        let face = if matches!(self.field, Field::Number(_)) {
            Face::Mono
        } else {
            Face::Regular
        };
        let pen = text.width(face, 14., &self.text[..self.cursor]);
        if face == Face::Mono {
            return (rect.right() - 10. - text.width(face, 14., &self.text))
                .max(rect.x + 10. - (pen - rect.w + 22.).max(0.));
        }
        rect.x + 10. - (pen - rect.w + 22.).max(0.)
    }
}
