//! Moving a stream to another display, and what a session may show.

use std::sync::Arc;
use std::time::Duration;

use deskstream_proto::control::{
    Display, DisplayId, HostMessage, MAX_MADE_DISPLAYS, Target, VirtualMode,
};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::streams::Changing;

/// How long a display's going may take to reach the host's list of displays once its capture
/// has noticed: longer than the Windows host's 2 s between listings.
const LIST_CATCHES_UP: Duration = Duration::from_secs(3);

/// Moves a stream to each display the client asks for, and to the main display when the
/// platform asks through its sink. Asks that come while a switch runs leave only the latest,
/// which runs once it is done.
pub(crate) async fn show_displays(
    changing: Changing,
    mut shows: watch::Receiver<Option<Target>>,
    displays: watch::Receiver<Vec<Display>>,
    made: Arc<[DisplayId]>,
    makes_displays: bool,
) {
    let slot = changing.slot;
    loop {
        let wanted = tokio::select! {
            changed = shows.changed() => {
                if changed.is_err() {
                    return;
                }
                *shows.borrow_and_update()
            }
            () = changing.sink.main_wanted() => displays
                .borrow()
                .iter()
                .find(|display| display.main)
                .map(|display| Target::Display(display.id)),
        };
        let Some(wanted) = wanted else {
            continue;
        };
        let checked = check_target(&wanted, &displays.borrow(), &made, makes_displays);
        let shown = match checked {
            Ok(()) => changing
                .exclusive(move |stream| match wanted {
                    Target::Display(id) if stream.info().display == id => Ok(None),
                    _ => stream.show(wanted).map(Some),
                })
                .await
                .unwrap_or_else(|| Err("the switch panicked".to_owned())),
            Err(reason) => Err(reason),
        };
        let told = match shown {
            Ok(None) => continue,
            Ok(Some(info)) => {
                info!(
                    slot,
                    display = info.display.0,
                    width = info.width,
                    height = info.height,
                    "the stream moved to another display"
                );
                changing.changed(info).await
            }
            Err(reason) => {
                warn!(slot, target = ?wanted, %reason, "could not show the display");
                changing
                    .tell(HostMessage::ShowRefused {
                        slot,
                        target: wanted,
                        reason,
                    })
                    .await
            }
        };
        if !told {
            return;
        }
    }
}

/// Whether the stream still shows display `gone`, once any switch under way has finished.
pub(crate) async fn still_shows(changing: &Changing, gone: DisplayId) -> bool {
    changing
        .exclusive(move |stream| stream.info().display == gone)
        .await
        .unwrap_or(true)
}

/// Moves a stream off display `gone`, which went away, to the host's main display, and tells the
/// client why the picture changed. True too when the client moved it elsewhere meanwhile; false
/// when no other display is the main one, or the move failed.
pub(crate) async fn move_off(
    changing: &Changing,
    mut displays: watch::Receiver<Vec<Display>>,
    gone: DisplayId,
) -> bool {
    let slot = changing.slot;
    let name = displays
        .borrow()
        .iter()
        .find(|display| display.id == gone)
        .map_or_else(
            || format!("display {}", gone.0),
            |display| display.name.clone(),
        );
    // The capture notices first; the list follows once the OS has rearranged its displays.
    let caught_up = displays.wait_for(|listed| listed.iter().all(|display| display.id != gone));
    let _ = tokio::time::timeout(LIST_CATCHES_UP, caught_up).await;
    let main = displays
        .borrow()
        .iter()
        .find(|display| display.main && display.id != gone)
        .map(|display| display.id);
    let Some(main) = main else {
        warn!(
            slot,
            display = gone.0,
            "a display went away and no other is the main one"
        );
        return false;
    };
    let moved = changing
        .exclusive(move |stream| {
            if stream.info().display != gone {
                return Ok(None);
            }
            stream.show(Target::Display(main)).map(Some)
        })
        .await
        .unwrap_or_else(|| Err("the switch panicked".to_owned()));
    match moved {
        Ok(None) => true,
        Ok(Some(info)) => {
            info!(
                slot,
                gone = gone.0,
                display = info.display.0,
                "the stream's display went away; it moved to the main display"
            );
            changing.info.send_replace(info);
            // A client gone meanwhile ends the session on its own.
            let _ = changing
                .tell(HostMessage::StreamMoved {
                    slot,
                    info,
                    gone: name,
                })
                .await;
            true
        }
        Err(reason) => {
            warn!(slot, display = gone.0, %reason, "could not move the stream off a display that went away");
            false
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

/// Whether a session may show `target`, among the host's `displays` and those `made` for it at
/// the start, which the host may not list yet, or why not, in lower case.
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
