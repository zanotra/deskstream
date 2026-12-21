use super::*;
use crate::chrome::Bar;
use std::time::{Duration, Instant};
use tiny_skia::Pixmap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorKind {
    Default,
    Pointer,
    Text,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Tab,
    Enter,
    Space,
    Escape,
    Left,
    Right,
    Home,
    End,
    Backspace,
    Delete,
    A,
    C,
    V,
    X,
}

/// Send one PointerDoubleClick in place of the second PointerDown. TextInput
/// carries committed text (including spaces). Command means Ctrl on Windows.
/// Suppress repeated Enter and Space key downs for button activation.
#[derive(Debug, Clone, PartialEq)]
pub enum InputEvent {
    PointerMoved {
        x: f32,
        y: f32,
    },
    PointerDown {
        x: f32,
        y: f32,
    },
    PointerUp {
        x: f32,
        y: f32,
    },
    PointerDoubleClick {
        x: f32,
        y: f32,
    },
    PointerExited,
    /// Positive deltas move down the page.
    Scroll {
        delta_y: f32,
    },
    KeyDown {
        key: Key,
        shift: bool,
        command: bool,
    },
    TextInput(String),
    Paste(String),
    FocusChanged(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FocusId {
    Action(UiAction),
    Card(usize),
    Field(Field),
    Back,
    OpenPair,
    SubmitPair,
    Select(String),
    ConfirmForget(bool),
    ConfirmUnpair(i32),
    Dismiss,
    Thumb,
    Drag,
    UpdateIcon,
    /// The update popup's panel, under its buttons.
    Popup,
}
impl From<UiAction> for FocusId {
    fn from(value: UiAction) -> Self {
        Self::Action(value)
    }
}

#[derive(Clone)]
pub(super) struct HitBox {
    pub id: FocusId,
    pub rect: Rect,
    pub fixed: bool,
}

#[derive(Default)]
pub(super) struct Interaction {
    pub focus: Option<FocusId>,
    pub hover: Option<FocusId>,
    pub pressed: Option<FocusId>,
    pub keyboard: bool,
    pub edit: Option<TextEditState>,
    pub scroll: f32,
    /// The open update popup: what it is beside, and where that was last drawn.
    pub popup: Option<(FocusId, Rect)>,
}

pub struct LauncherView {
    state: ViewState,
    input: Interaction,
    text: TextEngine,
    pixels: Option<Pixmap>,
    scale: f32,
    bar: Bar,
    hits: Vec<HitBox>,
    bottom: f32,
    max_scroll: f32,
    thumb_drag: Option<(f32, f32)>,
    pointer: Option<(f32, f32)>,
    last_press: Option<(FocusId, f32, f32, Instant)>,
    dirty: bool,
    spinning: bool,
    epoch: Instant,
    last_frame: Option<Instant>,
}

impl LauncherView {
    pub fn new(state: ViewState) -> Self {
        Self {
            state,
            input: Interaction::default(),
            text: TextEngine::default(),
            pixels: None,
            scale: 1.,
            bar: Bar::default(),
            hits: Vec::new(),
            bottom: 0.,
            max_scroll: 0.,
            thumb_drag: None,
            pointer: None,
            last_press: None,
            dirty: true,
            spinning: false,
            epoch: Instant::now(),
            last_frame: None,
        }
    }
    pub fn state(&self) -> &ViewState {
        &self.state
    }
    pub fn set_state(&mut self, state: ViewState) {
        if state == self.state {
            return;
        }
        if state.page != self.state.page || state.setup_step != self.state.setup_step {
            self.reset_page();
        } else if state.pairing != self.state.pairing
            || state.pair_address != self.state.pair_address
        {
            self.input.edit = None;
            self.input.focus = None;
            self.hits.clear();
        }
        // Cancel old targets before a reordering can give an index another owner.
        if !state
            .hosts
            .iter()
            .map(|r| &r.address)
            .eq(self.state.hosts.iter().map(|r| &r.address))
            || !state.paired_clients.iter().map(|r| &r.fingerprint).eq(self
                .state
                .paired_clients
                .iter()
                .map(|r| &r.fingerprint))
        {
            self.hits.clear();
            self.input.pressed = None;
            self.last_press = None;
            if self.input.edit.is_none() {
                self.input.focus = None;
            }
        }
        // Toggle actions carry the next value. Keep keyboard focus on the
        // same control after the core accepts or rejects the change.
        if let Some(FocusId::Action(action)) = &mut self.input.focus {
            match action {
                UiAction::HostToggled(next) => *next = !state.host_enabled,
                UiAction::SettingToggled(id, next) => {
                    if let Some(row) = state
                        .section_rows
                        .iter()
                        .chain(&state.device_rows)
                        .chain(&state.host_rows)
                        .find(|r| r.id == *id)
                    {
                        *next = !row.checked;
                    }
                }
                UiAction::HostClientClipboard(i, next) => {
                    if let Some(row) = state.paired_clients.get(*i) {
                        *next = !row.share_clipboard;
                    }
                }
                _ => {}
            }
        }
        self.state = state;
        self.dirty = true;
    }
    fn reset_page(&mut self) {
        self.input = Interaction::default();
        self.thumb_drag = None;
        self.hits.clear();
        self.spinning = false;
        self.last_press = None;
        self.dirty = true;
    }
    pub fn bar_regions(&self) -> Bar {
        self.bar
    }
    pub fn needs_animation(&self) -> bool {
        self.spinning && !self.state.reduced_motion
    }
    pub fn dirty(&self) -> bool {
        self.dirty
    }
    pub fn cursor(&self) -> CursorKind {
        match self.input.hover {
            Some(FocusId::Field(_)) => CursorKind::Text,
            None | Some(FocusId::Drag | FocusId::Thumb | FocusId::Popup) => CursorKind::Default,
            _ => CursorKind::Pointer,
        }
    }

    pub fn render(
        &mut self,
        width_px: u32,
        height_px: u32,
        scale: f32,
        now: Instant,
    ) -> Option<&Pixmap> {
        if width_px == 0 || height_px == 0 || !scale.is_finite() || scale <= 0. {
            return None;
        }
        if self
            .pixels
            .as_ref()
            .is_none_or(|p| (p.width(), p.height()) != (width_px, height_px))
        {
            self.pixels = Some(Pixmap::new(width_px, height_px)?);
            self.dirty = true;
        }
        if !self.dirty
            && self.scale == scale
            && (!self.needs_animation() || self.last_frame == Some(now))
        {
            return None;
        }
        self.scale = scale;
        self.last_frame = Some(now);
        let angle = if self.state.reduced_motion {
            0.
        } else {
            now.saturating_duration_since(self.epoch).subsec_nanos() as f32 * std::f32::consts::TAU
                / 1e9
        };
        // A collapsed row or resize can shorten the page under the viewport.
        loop {
            let mut frame = Frame::new(
                self.pixels.as_mut()?,
                &mut self.text,
                &self.state,
                &self.input,
                scale,
                angle,
            );
            let content = frame.page();
            self.bottom = frame.bottom;
            self.max_scroll = (content - (self.bottom - 40.)).max(0.);
            if self.input.scroll > self.max_scroll {
                self.input.scroll = self.max_scroll;
                continue;
            }
            self.bar = frame.chrome(self.max_scroll);
            self.hits = frame.hits;
            self.spinning = frame.spinning;
            // Keep where the popup's anchor was drawn, for when it is gone.
            if let Some((id, rect)) = &mut self.input.popup
                && let Some(hit) = self.hits.iter().find(|h| h.id == *id)
            {
                *rect = hit.rect;
            }
            let hover = self
                .pointer
                .and_then(|(x, y)| self.hit(x, y))
                .map(|hit| hit.id);
            if hover == self.input.hover {
                break;
            }
            self.input.hover = hover;
        }
        self.dirty = false;
        self.pixels.as_ref()
    }
    fn hit(&self, x: f32, y: f32) -> Option<HitBox> {
        self.hits
            .iter()
            .rev()
            .find(|h| h.rect.contains(x, y) && (h.fixed || (40.0..self.bottom).contains(&y)))
            .cloned()
    }
    fn hover(&mut self, point: Option<(f32, f32)>) {
        self.pointer = point;
        let id = point.and_then(|(x, y)| self.hit(x, y)).map(|h| h.id);
        self.dirty |= self.input.hover != id;
        self.input.hover = id;
    }
    fn scroll(&mut self, y: f32) {
        if !y.is_finite() {
            return;
        }
        let next = y.clamp(0., self.max_scroll);
        self.last_press = None;
        self.dirty |= self.input.scroll != next;
        self.input.scroll = next;
    }
    fn focus(&mut self, id: Option<FocusId>, keyboard: bool, actions: &mut Vec<UiAction>) {
        self.dirty |= self.input.keyboard != keyboard;
        self.input.keyboard = keyboard;
        if self.input.focus == id {
            return;
        }
        if let Some(mut edit) = self.input.edit.take() {
            edit.submit(actions);
        }
        if let Some(FocusId::Field(field)) = &id {
            self.input.edit = Some(TextEditState::new(field.clone(), &self.state));
        }
        self.input.focus = id;
        self.dirty = true;
    }
    fn tab(&mut self, back: bool, actions: &mut Vec<UiAction>) {
        let order: Vec<_> = self
            .hits
            .iter()
            .filter(|h| !matches!(h.id, FocusId::Thumb | FocusId::Drag | FocusId::Popup))
            .collect();
        let n = order.len();
        if n == 0 {
            return;
        }
        let current = order
            .iter()
            .position(|h| Some(&h.id) == self.input.focus.as_ref());
        let i = if back {
            (current.unwrap_or(0) + n - 1) % n
        } else {
            current.map_or(0, |i| (i + 1) % n)
        };
        let hit = order[i].clone();
        if !hit.fixed {
            let dy = (hit.rect.y - 40.).min(0.) + (hit.rect.y + hit.rect.h - self.bottom).max(0.);
            self.scroll(self.input.scroll + dy);
        }
        if let FocusId::Card(i) = hit.id {
            self.select(i);
        }
        self.focus(Some(hit.id), true, actions);
    }
    fn select(&mut self, i: usize) {
        if self.state.selected != i as i32 {
            self.state.selected = i as i32;
            self.state.confirming_forget = false;
            self.dirty = true;
        }
    }
    fn quick_act(&self, i: usize, actions: &mut Vec<UiAction>) {
        if self
            .state
            .hosts
            .get(i)
            .is_some_and(|r| r.can_act && r.action_primary)
        {
            actions.push(UiAction::Act(i));
        }
    }
    fn activate(&mut self, id: FocusId, actions: &mut Vec<UiAction>) {
        use FocusId::*;
        self.dirty = true;
        match id {
            Card(i) => self.select(i),
            ConfirmForget(value) => self.state.confirming_forget = value,
            ConfirmUnpair(i) => self.state.confirming_unpair = i,
            Select(id) => {
                self.state.open_select = if self.state.open_select == id {
                    String::new()
                } else {
                    id
                }
            }
            UpdateIcon => {
                self.input.popup = match self.input.popup {
                    Some(_) => None,
                    None => self.rect_of(&UpdateIcon).map(|r| (UpdateIcon, r)),
                };
            }
            Action(a) => {
                if a == UiAction::CheckForUpdates && self.input.popup.is_none() {
                    let id = Action(a.clone());
                    self.input.popup = self.rect_of(&id).map(|r| (id, r));
                }
                match &a {
                    UiAction::SettingChosen(id, _) if !self.state.open_select.is_empty() => {
                        self.state.open_select.clear();
                        self.input.focus = Some(Select(id.clone()));
                    }
                    UiAction::Forget(_) => self.state.confirming_forget = false,
                    UiAction::HostClientUnpair(_) => self.state.confirming_unpair = -1,
                    _ => {}
                }
                actions.push(a);
            }
            Dismiss => match self.state.page {
                Page::Hosts => self.state.notice.clear(),
                Page::Host => self.state.host_notice.clear(),
                Page::Pair => self.state.pair_error.clear(),
                _ => self.state.page_notice.clear(),
            },
            OpenPair => {
                self.state.page = Page::Pair;
                self.state.confirming_forget = false;
                self.reset_page();
            }
            SubmitPair => {
                let s = &self.state;
                if !s.pairing && !s.pair_address.is_empty() && !s.pair_pin.is_empty() {
                    actions.push(UiAction::Pair(s.pair_address.clone(), s.pair_pin.clone()));
                }
            }
            Back => {
                self.focus(None, false, actions);
                self.state.page = match self.state.page {
                    Page::Setup => {
                        if self.state.setup_step == SetupStep::Permissions {
                            actions.push(UiAction::SetupPermissionsBack);
                        }
                        return;
                    }
                    Page::Section | Page::Device | Page::Host => {
                        actions.push(UiAction::LeftPage);
                        match self.state.page {
                            Page::Section => Page::Settings,
                            Page::Host => self.state.host_return_page,
                            _ => Page::Hosts,
                        }
                    }
                    _ => Page::Hosts,
                };
                self.state.open_select.clear();
                self.state.page_notice.clear();
                self.state.host_notice.clear();
                self.state.confirming_unpair = -1;
                self.reset_page();
            }
            Field(_) | Thumb | Drag | Popup => {}
        }
    }
    fn rect_of(&self, id: &FocusId) -> Option<Rect> {
        self.hits.iter().find(|h| h.id == *id).map(|h| h.rect)
    }
    fn position_caret(&mut self, x: f32, selecting: bool) {
        let Some(edit) = &mut self.input.edit else {
            return;
        };
        let Some(hit) = self
            .hits
            .iter()
            .find(|h| Some(&h.id) == self.input.focus.as_ref())
        else {
            return;
        };
        let start = edit.field_start(&mut self.text, hit.rect);
        let offset = (x - start).max(0.);
        let pos = self.text.fit(
            if matches!(edit.field, Field::Number(_)) {
                Face::Mono
            } else {
                Face::Regular
            },
            14.,
            &edit.text,
            offset,
        );
        self.dirty |= pos != edit.cursor || !selecting;
        edit.cursor = pos;
        if !selecting {
            edit.anchor = pos;
        }
    }
    fn down(&mut self, x: f32, y: f32, double: bool, actions: &mut Vec<UiAction>) {
        self.hover(Some((x, y)));
        // A press outside the popup closes it, except on the icon, which toggles it.
        if self.input.popup.is_some()
            && self.input.hover != Some(FocusId::UpdateIcon)
            && !self
                .rect_of(&FocusId::Popup)
                .is_some_and(|r| r.contains(x, y))
        {
            self.input.popup = None;
            self.dirty = true;
        }
        let now = Instant::now();
        let last = self.last_press.take();
        // Expansion may move another card's button under the second press.
        let id = self.input.hover.clone();
        if let Some((previous, px, py, at)) = last
            && (x - px).abs() < 5.
            && (y - py).abs() < 5.
            && (double
                || now.duration_since(at) < Duration::from_millis(self.state.double_click_ms))
            && !matches!(previous, FocusId::Field(_))
        {
            if let FocusId::Card(i) = previous {
                self.quick_act(i, actions);
            }
            self.input.pressed = None;
            return;
        }
        if let Some(id) = &id {
            self.last_press = Some((id.clone(), x, y, now));
        }
        match &id {
            Some(FocusId::Thumb) => {
                self.thumb_drag = Some((y, self.input.scroll));
                return;
            }
            Some(FocusId::Drag) => {
                actions.push(UiAction::DragWindow);
                return;
            }
            _ => {}
        }
        self.focus(id.clone(), false, actions);
        if let Some(FocusId::Field(_)) = id {
            self.position_caret(x, false);
            if double && let Some(edit) = &mut self.input.edit {
                edit.anchor = 0;
                edit.cursor = edit.text.len();
            }
        }
        if double && let Some(FocusId::Card(i)) = id {
            self.quick_act(i, actions);
            return;
        }
        // A double-click must not confirm a destructive action exposed by click one.
        self.input.pressed = if double { None } else { id };
        self.dirty |= self.input.pressed.is_some();
    }
    pub fn input(&mut self, event: InputEvent) -> Vec<UiAction> {
        use InputEvent::*;
        let mut actions = Vec::new();
        match event {
            PointerMoved { x, y } => {
                if let Some((start, offset)) = self.thumb_drag {
                    if let Some(thumb) = self.hits.iter().find(|h| h.id == FocusId::Thumb) {
                        let travel = (self.bottom - 40. - thumb.rect.h).max(1.);
                        self.scroll(offset + (y - start) * self.max_scroll / travel);
                    }
                } else if matches!(self.input.pressed, Some(FocusId::Field(_))) {
                    self.position_caret(x, true);
                }
                self.hover(Some((x, y)));
            }
            PointerExited => self.hover(None),
            PointerDown { x, y } => self.down(x, y, false, &mut actions),
            PointerDoubleClick { x, y } => self.down(x, y, true, &mut actions),
            PointerUp { x, y } => {
                self.hover(Some((x, y)));
                self.thumb_drag = None;
                if let Some(pressed) = self.input.pressed.take() {
                    self.dirty = true;
                    if Some(&pressed) == self.input.hover.as_ref() {
                        self.activate(pressed, &mut actions);
                    }
                }
            }
            Scroll { delta_y } => self.scroll(self.input.scroll + delta_y),
            FocusChanged(value) => {
                self.dirty |= self.state.window_active != value;
                self.state.window_active = value;
                if !value {
                    self.focus(None, false, &mut actions);
                    self.input.pressed = None;
                    self.thumb_drag = None;
                }
            }
            KeyDown {
                key: Key::Tab,
                shift,
                ..
            } => self.tab(shift, &mut actions),
            KeyDown {
                key: Key::Escape, ..
            } => {
                if self.input.popup.take().is_some() {
                    self.dirty = true;
                } else if !self.state.open_select.is_empty() {
                    self.state.open_select.clear();
                    self.dirty = true;
                } else if self.state.page != Page::Hosts {
                    self.activate(FocusId::Back, &mut actions);
                }
            }
            KeyDown {
                key: Key::Enter, ..
            } if self.input.edit.is_some() => match self.input.focus {
                Some(FocusId::Field(Field::Address)) => {
                    self.focus(Some(FocusId::Field(Field::Pin)), true, &mut actions)
                }
                Some(FocusId::Field(Field::Pin)) => {
                    self.activate(FocusId::SubmitPair, &mut actions)
                }
                _ => self.focus(None, false, &mut actions),
            },
            KeyDown {
                key: Key::Space | Key::Enter,
                ..
            } if self.input.edit.is_none() => {
                if let Some(id) = self.input.focus.clone()
                    && self.hits.iter().any(|h| h.id == id)
                {
                    if let FocusId::Card(i) = id {
                        self.quick_act(i, &mut actions);
                    } else {
                        self.activate(id, &mut actions);
                    }
                }
            }
            other => {
                if let Some(edit) = &mut self.input.edit {
                    let old = edit.text.clone();
                    let positions = (edit.anchor, edit.cursor);
                    match other {
                        KeyDown {
                            key,
                            shift,
                            command,
                        } => edit.key(key, shift, command, &mut actions),
                        TextInput(text) | Paste(text) => edit.replace(&text),
                        _ => {}
                    }
                    self.dirty |= positions != (edit.anchor, edit.cursor);
                    if old != edit.text {
                        edit.update(&mut self.state, &mut actions);
                        self.dirty = true;
                    }
                }
            }
        }
        actions
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
