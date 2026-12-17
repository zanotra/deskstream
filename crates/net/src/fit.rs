//! Restarting the encoder while a session runs: in the formats the client asks for, and when it
//! makes frames larger than the client's decoder takes.

use std::sync::Arc;
use std::time::Duration;

use macstream_proto::control::{HostMessage, StreamInfo, VideoFormat};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::frames::FrameSink;
use crate::host::{PlatformSession, common_formats};
use crate::switch::exclusive;

/// How far frames too large for the client may push the bitrate down. Below a quarter the
/// Mac's encoder drops frames instead of making them smaller.
const MAX_BITRATE_DIVISOR: u32 = 4;
/// How long to wait before another keyframe when no setting makes frames fit the client's decoder.
const KEYFRAME_RETRY: Duration = Duration::from_secs(1);

/// What a session's stream may be restarted with, and what it has.
pub(crate) struct Adapting {
    pub platform: Arc<dyn PlatformSession>,
    pub restarting: Arc<tokio::sync::Mutex<()>>,
    pub sink: FrameSink,
    /// The formats this machine encodes.
    pub encodable: Vec<VideoFormat>,
    /// The formats both sides could use as the session started, the client's favourite first.
    pub formats: Vec<VideoFormat>,
    pub stream: StreamInfo,
    pub messages: mpsc::Sender<HostMessage>,
}

/// Keeps the stream in the formats the client asks for, and its frames within what the client's
/// decoder takes.
///
/// The first frame too large halves the bitrate, which makes keyframes smaller; the next switches
/// a full-chroma stream to the client's favourite 4:2:0 format, whose keyframes are far smaller
/// still; any after that halve the bitrate again, down to a quarter. The session never ends over
/// it. A change of formats keeps the bitrate the stream has.
pub(crate) async fn adapt_stream(
    adapting: Adapting,
    mut wanted: watch::Receiver<Option<Vec<VideoFormat>>>,
) {
    let mut state = State {
        fallback: fallback(&adapting.formats),
        adapting,
        divisor: 1,
    };
    loop {
        let going = tokio::select! {
            bytes = state.adapting.sink.oversized() => state.fit(bytes).await,
            Ok(()) = wanted.changed() => {
                let asked = wanted.borrow_and_update().clone();
                match asked {
                    Some(asked) => state.want(&asked).await,
                    None => true,
                }
            }
        };
        if !going {
            return;
        }
    }
}

struct State {
    adapting: Adapting,
    divisor: u32,
    /// The 4:2:0 format to fall back to, if the client takes one and the stream is not in it.
    fallback: Option<VideoFormat>,
}

impl State {
    /// Makes the frames smaller after one of `bytes` was too large. False once the session is
    /// gone.
    async fn fit(&mut self, bytes: usize) -> bool {
        let limit = self.adapting.sink.frame_limit();
        let stream = self.adapting.stream;
        let (format, next_divisor) = match self.fallback {
            Some(format) if self.divisor > 1 && stream.format.full_chroma() => (format, 1),
            _ => (stream.format, (self.divisor * 2).min(MAX_BITRATE_DIVISOR)),
        };
        if (format, next_divisor) == (stream.format, self.divisor) {
            warn!(
                bytes,
                limit, "dropped a frame too large for the client's decoder"
            );
            retry_keyframe(&self.adapting.sink).await;
            return true;
        }
        warn!(
            bytes,
            limit,
            from = stream.format.name(),
            to = format.name(),
            bitrate_divisor = next_divisor,
            "a frame was too large for the client's decoder; restarting the encoder"
        );
        match self.restart(format, next_divisor).await {
            Ok(restarted) => {
                self.divisor = next_divisor;
                self.changed(restarted).await
            }
            Err(reason) => {
                warn!(%reason, "could not restart the encoder; carrying on as before");
                if format != stream.format {
                    self.fallback = None;
                }
                retry_keyframe(&self.adapting.sink).await;
                true
            }
        }
    }

    /// Moves the stream to the first of `asked` this machine encodes. False once the session is
    /// gone.
    async fn want(&mut self, asked: &[VideoFormat]) -> bool {
        let formats = common_formats(asked, &self.adapting.encodable);
        if formats.is_empty() {
            let reason = format!(
                "the host encodes {} and the client asked for {}",
                VideoFormat::names(&self.adapting.encodable),
                VideoFormat::names(asked)
            );
            return self.refuse(reason).await;
        }
        // As at the start of a session, the first that has a working encoder; the stream's own
        // format needs no restart, though the client hears why the ones before it failed.
        let mut failed = Vec::new();
        for &format in &formats {
            if format == self.adapting.stream.format {
                self.fallback = fallback(&formats);
                return failed.is_empty() || self.refuse(failed.join("; ")).await;
            }
            match self.restart(format, self.divisor).await {
                Ok(restarted) => {
                    self.fallback = fallback(&formats);
                    return self.changed(restarted).await;
                }
                Err(reason) => {
                    warn!(format = format.name(), %reason, "could not restart the encoder");
                    failed.push(format!("{}: {reason}", format.name()));
                }
            }
        }
        self.refuse(failed.join("; ")).await
    }

    async fn restart(&self, format: VideoFormat, divisor: u32) -> Result<StreamInfo, String> {
        exclusive(
            &self.adapting.platform,
            &self.adapting.restarting,
            move |platform| platform.restart(format, divisor),
        )
        .await
        .unwrap_or_else(|| Err("the restart panicked".to_owned()))
    }

    /// Tells the client of the stream it has now. False once the session is gone.
    async fn changed(&mut self, restarted: StreamInfo) -> bool {
        let before = std::mem::replace(&mut self.adapting.stream, restarted);
        if restarted == before {
            return true;
        }
        info!(
            format = restarted.format.name(),
            width = restarted.width,
            height = restarted.height,
            "the stream changed"
        );
        self.adapting
            .messages
            .send(HostMessage::StreamChanged(restarted))
            .await
            .is_ok()
    }

    async fn refuse(&self, reason: String) -> bool {
        warn!(%reason, "could not stream the formats the client asked for");
        self.adapting
            .messages
            .send(HostMessage::FormatsRefused { reason })
            .await
            .is_ok()
    }
}

fn fallback(formats: &[VideoFormat]) -> Option<VideoFormat> {
    formats.iter().copied().find(|format| !format.full_chroma())
}

/// Asks for another keyframe of an unchanged stream, after a pause, in case the picture got
/// simpler. The sink dropped the last one, so nothing else would ask.
async fn retry_keyframe(sink: &FrameSink) {
    tokio::time::sleep(KEYFRAME_RETRY).await;
    sink.request_keyframe();
}
