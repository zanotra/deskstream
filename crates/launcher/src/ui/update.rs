use super::*;
use UiAction as A;

const WIDTH: f32 = 320.;
const PAD: f32 = 14.;

impl Frame<'_> {
    /// The update icon left of the version in the footer, when a newer version is known. Returns
    /// where the version starts.
    pub fn update_badge(&mut self, y: f32) -> f32 {
        if !self.s.update.badge {
            return self.x;
        }
        let r = Rect::new(self.x - 6., y + 4., 28., 24.);
        let hover = self.hit(r, FocusId::UpdateIcon);
        if hover {
            self.rect(r, 7., self.p.muted);
        }
        let c = if hover {
            self.p.primary_hover
        } else {
            self.p.primary
        };
        self.icon(Glyph::Update, self.x, y + 16., 16., c);
        self.x + 24.
    }

    /// The update popup beside the control that opened it, above it where there is room.
    pub fn update_popup(&mut self, anchor: Rect) {
        let p = self.p;
        let u = &self.s.update;
        let w = WIDTH.min(self.w - 16.);
        let inner = w - 2. * PAD;
        let detail = self.text.wrap(Face::Regular, 13., &u.detail, inner).len() as f32;
        let mut h = PAD + 18. + detail * 17. + PAD;
        if u.stage == UpdateStage::Downloading {
            h += 14.;
        }
        let notes = u.badge && u.stage != UpdateStage::Installing;
        if notes || !u.action.is_empty() {
            h += 44.;
        }
        let x = if anchor.x + anchor.w / 2. < self.w / 2. {
            anchor.x
        } else {
            anchor.right() - w
        }
        .clamp(8., (self.w - w - 8.).max(8.));
        let above = anchor.y - 8. - h;
        let y = if above >= 48. {
            above
        } else {
            (anchor.y + anchor.h + 8.).min(self.h - h - 8.)
        };
        let r = Rect::new(x, y, w, h);
        // Covers the page under the popup, so a click inside it lands on nothing else.
        self.hit(r, FocusId::Popup);
        self.panel(r, 12., p.border_strong, p.card);

        let (glyph, c) = match u.stage {
            UpdateStage::Checking | UpdateStage::Installing => (Glyph::Loader, p.muted_fg),
            UpdateStage::Latest => (Glyph::Check, p.ok),
            UpdateStage::Failed => (Glyph::Alert, p.error),
            UpdateStage::Available | UpdateStage::Ready | UpdateStage::Installed => {
                (Glyph::Update, p.primary)
            }
            UpdateStage::Downloading => (Glyph::Download, p.primary),
        };
        let mut top = y + PAD;
        self.icon(glyph, x + PAD, top + 9., 16., c);
        self.line(
            (x + PAD + 24., top + 9.),
            inner - 24.,
            &u.title,
            Face::SemiBold,
            14.,
            p.fg,
        );
        top += 18.;
        let ink = if u.stage == UpdateStage::Failed {
            p.error
        } else {
            p.muted_fg
        };
        top = self.paragraph(x + PAD, top + 4., inner, &u.detail, 13., ink) - 4.;
        if u.stage == UpdateStage::Downloading {
            top += 10.;
            self.rect(Rect::new(x + PAD, top, inner, 4.), 2., p.muted);
            if let Some(progress) = u.progress {
                self.rect(Rect::new(x + PAD, top, inner * progress, 4.), 2., p.primary);
            }
            top += 4.;
        }
        if notes || !u.action.is_empty() {
            let mut right = x + w - PAD;
            let y = top + 12.;
            if !u.action.is_empty() {
                let style = if u.can_act {
                    Style::Primary
                } else {
                    Style::Disabled
                };
                right = self.button(right, y, &u.action, Glyph::None, style, A::Update) - 8.;
            }
            if notes {
                // A failed update's page is where to download it by hand.
                self.button(
                    right,
                    y,
                    if u.stage == UpdateStage::Failed {
                        "Release page"
                    } else {
                        "What's new"
                    },
                    Glyph::External,
                    Style::Normal,
                    A::OpenReleaseNotes,
                );
            }
        }
    }
}
