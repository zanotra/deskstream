//! Changes to a running stream, one at a time: moving it to another display, and the restarts
//! that make frames fit the client.

use std::sync::Arc;

use macstream_proto::control::{Display, HostMessage, MAX_MADE_DISPLAYS, Target, VirtualMode};
use tokio::sync::{Mutex, mpsc, watch};
use tracing::{info, warn};

use crate::FrameSink;
use crate::host::PlatformSession;

/// Runs `work` on a blocking thread while holding `changing`, so changes to the stream never
/// overlap, and a session that ends meanwhile waits for it. None when `work` panicked.
pub(crate) async fn exclusive<T: Send + 'static>(
    platform: &Arc<dyn PlatformSession>,
    changing: &Arc<Mutex<()>>,
    work: impl FnOnce(&dyn PlatformSession) -> T + Send + 'static,
) -> Option<T> {
    let busy = Arc::clone(changing).lock_owned().await;
    let platform = Arc::clone(platform);
    tokio::task::spawn_blocking(move || {
        let done = work(&*platform);
        // The platform first: once `busy` goes, the session may drop the last reference, which
        // must stop the capture on its own blocking thread.
        drop(platform);
        drop(busy);
        done
    })
    .await
    .ok()
}

/// Moves the stream to each display the client asks for, and to the main display when the
/// platform asks through `sink`. Asks that come while a switch runs leave only the latest, which
/// runs once it is done.
pub(crate) async fn show_displays(
    platform: Arc<dyn PlatformSession>,
    changing: Arc<Mutex<()>>,
    mut shows: watch::Receiver<Option<Target>>,
    displays: watch::Receiver<Vec<Display>>,
    makes_displays: bool,
    sink: FrameSink,
    messages: mpsc::Sender<HostMessage>,
) {
    loop {
        let wanted = tokio::select! {
            changed = shows.changed() => {
                if changed.is_err() {
                    return;
                }
                *shows.borrow_and_update()
            }
            () = sink.main_wanted() => displays
                .borrow()
                .iter()
                .find(|display| display.main)
                .map(|display| Target::Display(display.id)),
        };
        let Some(wanted) = wanted else {
            continue;
        };
        let checked = check_target(&wanted, &displays.borrow(), makes_displays);
        let shown = match checked {
            Ok(()) => exclusive(&platform, &changing, move |platform| match wanted {
                Target::Display(id) if platform.info().display == id => Ok(None),
                _ => platform.show(wanted).map(Some),
            })
            .await
            .unwrap_or_else(|| Err("the switch panicked".to_owned())),
            Err(reason) => Err(reason),
        };
        let message = match shown {
            Ok(None) => continue,
            Ok(Some(info)) => {
                info!(
                    display = info.display.0,
                    width = info.width,
                    height = info.height,
                    "the stream moved to another display"
                );
                HostMessage::StreamChanged(info)
            }
            Err(reason) => {
                warn!(target = ?wanted, %reason, "could not show the display");
                HostMessage::ShowRefused {
                    target: wanted,
                    reason,
                }
            }
        };
        if messages.send(message).await.is_err() {
            return;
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

/// Whether a session may show `target`, or why not, in lower case.
pub(crate) fn check_target(
    target: &Target,
    displays: &[Display],
    makes_displays: bool,
) -> Result<(), String> {
    match target {
        Target::Display(id) if displays.iter().any(|listed| listed.id == *id) => Ok(()),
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
