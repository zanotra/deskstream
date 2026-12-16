//! Changes to a running stream, one at a time: moving it to another display, and the restarts
//! that make frames fit the client.

use std::sync::Arc;

use macstream_proto::control::{Display, DisplayId, HostMessage};
use tokio::sync::{Mutex, mpsc, watch};
use tracing::{info, warn};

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

/// Moves the stream to each display the client asks for. Asks that come while a switch runs
/// leave only the latest, which runs once it is done.
pub(crate) async fn show_displays(
    platform: Arc<dyn PlatformSession>,
    changing: Arc<Mutex<()>>,
    mut shows: watch::Receiver<Option<DisplayId>>,
    displays: watch::Receiver<Vec<Display>>,
    messages: mpsc::Sender<HostMessage>,
) {
    while shows.changed().await.is_ok() {
        let Some(wanted) = *shows.borrow_and_update() else {
            continue;
        };
        let listed = displays.borrow().iter().any(|listed| listed.id == wanted);
        let shown = if listed {
            exclusive(&platform, &changing, move |platform| {
                if platform.info().display == wanted {
                    Ok(None)
                } else {
                    platform.show(wanted).map(Some)
                }
            })
            .await
            .unwrap_or_else(|| Err("the switch panicked".to_owned()))
        } else {
            Err("the host has no such display".to_owned())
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
                warn!(display = wanted.0, %reason, "could not show the display");
                HostMessage::ShowRefused {
                    display: wanted,
                    reason,
                }
            }
        };
        if messages.send(message).await.is_err() {
            return;
        }
    }
}
