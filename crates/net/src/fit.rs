//! What the host does when its encoder makes frames larger than the client's decoder takes.

use std::sync::Arc;
use std::time::Duration;

use macstream_proto::control::{HostMessage, StreamInfo, VideoFormat};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::frames::FrameSink;
use crate::host::PlatformSession;

/// How far frames too large for the client may push the bitrate down. Below a quarter the
/// Mac's encoder drops frames instead of making them smaller.
const MAX_BITRATE_DIVISOR: u32 = 4;
/// How long to wait before another keyframe when no setting makes frames fit the client's decoder.
const KEYFRAME_RETRY: Duration = Duration::from_secs(1);

/// Keeps frames within what the client's decoder takes. The first frame too large halves the
/// bitrate, which makes keyframes smaller; the next switches a full-chroma stream to the client's
/// favourite 4:2:0 format, whose keyframes are far smaller still; any after that halve the
/// bitrate again, down to a quarter. The session never ends over it.
pub(crate) async fn fit_frames_to_client(
    platform: Arc<dyn PlatformSession>,
    restarting: Arc<tokio::sync::Mutex<()>>,
    sink: FrameSink,
    formats: Vec<VideoFormat>,
    mut stream: StreamInfo,
    messages: mpsc::Sender<HostMessage>,
) {
    let mut divisor = 1;
    let mut fallback = formats.iter().copied().find(|format| !format.full_chroma());
    loop {
        let bytes = sink.oversized().await;
        let limit = sink.frame_limit();
        let (format, next_divisor) = match fallback {
            Some(format) if divisor > 1 && stream.format.full_chroma() => (format, 1),
            _ => (stream.format, (divisor * 2).min(MAX_BITRATE_DIVISOR)),
        };
        if (format, next_divisor) == (stream.format, divisor) {
            warn!(
                bytes,
                limit, "dropped a frame too large for the client's decoder"
            );
            retry_keyframe(&sink).await;
            continue;
        }
        warn!(
            bytes,
            limit,
            from = stream.format.name(),
            to = format.name(),
            bitrate_divisor = next_divisor,
            "a frame was too large for the client's decoder; restarting the encoder"
        );
        // Held until the restart is done, which the session waits for before it ends.
        let busy = Arc::clone(&restarting).lock_owned().await;
        let platform = Arc::clone(&platform);
        let restarted = tokio::task::spawn_blocking(move || {
            let restarted = platform.restart(format, next_divisor);
            // The platform first: once `busy` goes, the session may drop the last reference.
            drop(platform);
            drop(busy);
            restarted
        })
        .await
        .unwrap_or_else(|_| Err("the restart panicked".to_owned()));
        match restarted {
            Ok(restarted) => {
                divisor = next_divisor;
                if restarted != stream {
                    info!(
                        format = restarted.format.name(),
                        width = restarted.width,
                        height = restarted.height,
                        "the stream changed"
                    );
                    if messages
                        .send(HostMessage::StreamChanged(restarted))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                stream = restarted;
            }
            Err(reason) => {
                warn!(%reason, "could not restart the encoder; carrying on as before");
                if format != stream.format {
                    fallback = None;
                }
                retry_keyframe(&sink).await;
            }
        }
    }
}

/// Asks for another keyframe of an unchanged stream, after a pause, in case the picture got
/// simpler. The sink dropped the last one, so nothing else would ask.
async fn retry_keyframe(sink: &FrameSink) {
    tokio::time::sleep(KEYFRAME_RETRY).await;
    sink.request_keyframe();
}
