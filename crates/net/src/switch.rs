//! Moving a stream to another display, and what a session may show.

use std::time::Duration;

use deskstream_proto::control::{
    Display, DisplayId, HostMessage, MAX_MADE_DISPLAYS, Target, VirtualMode,
};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use tracing::warn;

use crate::frames::Stop;
use crate::streams::Controller;

/// How long a display's going may take to reach the host's list of displays once its capture
/// has noticed: longer than the Windows host's 2 s between listings.
const LIST_CATCHES_UP: Duration = Duration::from_secs(3);

pub(crate) struct Displays {
    listed: watch::Receiver<Vec<Display>>,
    made: watch::Receiver<Vec<DisplayId>>,
    makes_displays: bool,
    lost: Option<Lost>,
}

struct Lost {
    id: DisplayId,
    name: String,
    deadline: Instant,
}

impl Displays {
    pub fn new(
        listed: watch::Receiver<Vec<Display>>,
        made: watch::Receiver<Vec<DisplayId>>,
        makes_displays: bool,
    ) -> Self {
        Self {
            listed,
            made,
            makes_displays,
            lost: None,
        }
    }

    pub fn main(&self) -> Option<DisplayId> {
        self.listed.borrow().iter().find(|d| d.main).map(|d| d.id)
    }

    pub fn is_lost(&self) -> bool {
        self.lost.is_some()
    }

    pub fn lost(&mut self, id: DisplayId) {
        self.lost.get_or_insert_with(|| {
            let name = self
                .listed
                .borrow()
                .iter()
                .find(|d| d.id == id)
                .map_or_else(|| format!("display {}", id.0), |d| d.name.clone());
            Lost {
                id,
                name,
                deadline: Instant::now() + LIST_CATCHES_UP,
            }
        });
    }

    pub fn moved(&mut self) {
        self.lost = None;
    }

    /// Keep the original deadline across other requests. A successful switch
    /// while the list catches up cancels the pending move.
    pub async fn caught_up(&mut self) {
        let Some(lost) = &self.lost else {
            return std::future::pending().await;
        };
        let caught_up = self
            .listed
            .wait_for(|listed| listed.iter().all(|d| d.id != lost.id));
        // On timeout or a closed list, use the last known main display.
        let _ = timeout_at(lost.deadline, caught_up).await;
    }
}

impl Controller {
    pub async fn show(&mut self, target: Target) {
        let displays = &self.displays;
        let checked = check_target(
            &target,
            &displays.listed.borrow(),
            &displays.made.borrow(),
            displays.makes_displays,
        );
        let shown = match checked {
            Ok(()) if target == Target::Display(self.current().display) => return,
            Ok(()) => {
                self.change(None, self.video.divisor, move |stream| stream.show(target))
                    .await
            }
            Err(reason) => Err(reason),
        };
        if let Err(reason) = shown {
            let slot = self.slot;
            warn!(slot, ?target, %reason, "could not show the display");
            self.tell(HostMessage::ShowRefused {
                slot,
                target,
                reason,
            })
            .await;
        }
    }

    pub async fn move_off(&mut self) -> Option<Stop> {
        let lost = self.displays.lost.take()?;
        let gone = lost.id;
        let slot = self.slot;
        let Some(main) = self.displays.main().filter(|&id| id != gone) else {
            warn!(
                slot,
                display = gone.0,
                "a display went away and no other is the main one"
            );
            return Some(Stop::DisplayGone(gone));
        };
        match self
            .change(Some(lost.name), self.video.divisor, move |stream| {
                stream.show(Target::Display(main))
            })
            .await
        {
            Ok(()) => None,
            Err(reason) => {
                warn!(slot, display = gone.0, %reason, "could not move the stream off a display that went away");
                Some(Stop::DisplayGone(gone))
            }
        }
    }
}

/// Whether a host makes displays of every shape in `make`, and of `show` when that is another
/// shape, as many as that, or why not.
pub(crate) fn check_make(make: &[VirtualMode], show: Option<&Target>) -> Result<(), String> {
    let another = match show {
        Some(Target::Virtual(mode)) => !make.contains(mode),
        _ => false,
    };
    let count = make.len() + usize::from(another);
    if count > MAX_MADE_DISPLAYS {
        return Err(format!(
            "a session has at most {MAX_MADE_DISPLAYS} made displays, not {count}"
        ));
    }
    make.iter().try_for_each(VirtualMode::check)
}

/// Whether a session may show `target`, among the host's `displays` and those `made` for its
/// hello, which the host may not list yet, or why not, in lower case.
pub(crate) fn check_target(
    target: &Target,
    displays: &[Display],
    made: &[DisplayId],
    makes_displays: bool,
) -> Result<(), String> {
    match target {
        Target::Display(id) if displays.iter().any(|listed| listed.id == *id) => Ok(()),
        Target::Display(id) if made.contains(id) => Ok(()),
        Target::Display(id) => Err(format!(
            "the host has no display {}; it has {}",
            id.0,
            names(displays)
        )),
        Target::Virtual(_) if !makes_displays => {
            Err("this host cannot make a display for a session".to_owned())
        }
        Target::Virtual(mode) => mode.check(),
    }
}

/// The displays by name and id, as one phrase.
pub(crate) fn names(displays: &[Display]) -> String {
    if displays.is_empty() {
        return "no displays".to_owned();
    }
    let names: Vec<String> = displays
        .iter()
        .map(|display| format!("{} ({})", display.name, display.id.0))
        .collect();
    names.join(", ")
}
