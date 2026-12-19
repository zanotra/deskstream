//! Restarting the encoder while a session runs: in the video the client asks for, when it
//! makes frames larger than the client's decoder takes, and when the platform's limits change.

use std::time::Duration;

use deskstream_proto::control::{Fit, HostMessage, StreamInfo, VideoFormat};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::frames::{FrameSink, client_limit};
use crate::host::common_formats;
use crate::streams::Changing;

/// How far frames too large for the client may push the bitrate down. Below a quarter the
/// Mac's encoder drops frames instead of making them smaller.
const MAX_BITRATE_DIVISOR: u32 = 4;
/// How long to wait before another keyframe when no setting makes frames fit the client's decoder.
const KEYFRAME_RETRY: Duration = Duration::from_secs(1);

/// Keeps a stream in the formats and fit the client asks for, and its frames within what the
/// client's decoder takes. `encodable` are the formats this machine encodes, `formats` those both
/// sides could use as the stream started, the client's favourite first, and `fit` what it started
/// sized to.
///
/// The first frame too large halves the bitrate, which makes keyframes smaller; the next switches
/// a full-chroma stream to the client's favourite 4:2:0 format, whose keyframes are far smaller
/// still; any after that halve the bitrate again, down to a quarter. The session never ends over
/// it. A change of video keeps the bitrate divisor the stream has, and so does a restart the
/// platform asks for through the sink.
pub(crate) async fn adapt_stream(
    changing: Changing,
    encodable: Vec<VideoFormat>,
    formats: Vec<VideoFormat>,
    fit: Fit,
    mut wanted: watch::Receiver<Option<(Vec<VideoFormat>, Fit)>>,
) {
    let mut state = State {
        fallback: fallback(&formats),
        changing,
        encodable,
        fit,
        divisor: 1,
    };
    loop {
        let going = tokio::select! {
            bytes = state.changing.sink.oversized() => state.fit(bytes).await,
            () = state.changing.sink.refit_wanted() => state.refit().await,
            Ok(()) = wanted.changed() => {
                let asked = wanted.borrow_and_update().clone();
                match asked {
                    Some((formats, fit)) => state.want(&formats, fit).await,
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
    changing: Changing,
    encodable: Vec<VideoFormat>,
    /// What the stream is sized to.
    fit: Fit,
    divisor: u32,
    /// The 4:2:0 format to fall back to, if the client takes one and the stream is not in it.
    fallback: Option<VideoFormat>,
}

impl State {
    /// Makes the frames smaller after one of `bytes` was too large. False once the session is
    /// gone.
    async fn fit(&mut self, bytes: usize) -> bool {
        let limit = self.changing.sink.frame_limit();
        let stream = *self.changing.info.borrow();
        let (format, next_divisor) = match self.fallback {
            Some(format) if self.divisor > 1 && stream.format.full_chroma() => (format, 1),
            _ => (stream.format, (self.divisor * 2).min(MAX_BITRATE_DIVISOR)),
        };
        if (format, next_divisor) == (stream.format, self.divisor) {
            warn!(
                slot = self.changing.slot,
                bytes, limit, "dropped a frame too large for the client's decoder"
            );
            retry_keyframe(&self.changing.sink).await;
            return true;
        }
        warn!(
            slot = self.changing.slot,
            bytes,
            limit,
            from = stream.format.name(),
            to = format.name(),
            bitrate_divisor = next_divisor,
            "a frame was too large for the client's decoder; restarting the encoder"
        );
        match self.restart(format, self.fit, next_divisor).await {
            Ok(restarted) => {
                self.divisor = next_divisor;
                self.changed(restarted).await
            }
            Err(reason) => {
                warn!(slot = self.changing.slot, %reason, "could not restart the encoder; carrying on as before");
                if format != stream.format {
                    self.fallback = None;
                }
                retry_keyframe(&self.changing.sink).await;
                true
            }
        }
    }

    /// Moves the stream to the first of `asked` this machine encodes, sized to `fit`. False once
    /// the session is gone.
    async fn want(&mut self, asked: &[VideoFormat], fit: Fit) -> bool {
        let formats = common_formats(asked, &self.encodable);
        if formats.is_empty() {
            let reason = format!(
                "the host encodes {} and the client asked for {}",
                VideoFormat::names(&self.encodable),
                VideoFormat::names(asked)
            );
            return self.refuse(reason).await;
        }
        // As at the start of a session, the first that has a working encoder; the stream's own
        // format at its own fit needs no restart, though the client hears why the ones before it
        // failed.
        let mut failed = Vec::new();
        let current = self.changing.info.borrow().format;
        for &format in &formats {
            if format == current && fit == self.fit {
                self.fallback = fallback(&formats);
                return failed.is_empty() || self.refuse(failed.join("; ")).await;
            }
            match self.restart(format, fit, self.divisor).await {
                Ok(restarted) => {
                    self.fallback = fallback(&formats);
                    self.fit = fit;
                    return self.changed(restarted).await;
                }
                Err(reason) => {
                    warn!(slot = self.changing.slot, format = format.name(), %reason, "could not restart the encoder");
                    failed.push(format!("{}: {reason}", format.name()));
                }
            }
        }
        self.refuse(failed.join("; ")).await
    }

    /// Restarts the stream in its format, fit and bitrate, for the platform to apply its limits
    /// now. False once the session is gone.
    async fn refit(&mut self) -> bool {
        let format = self.changing.info.borrow().format;
        match self.restart(format, self.fit, self.divisor).await {
            Ok(restarted) => self.changed(restarted).await,
            Err(reason) => {
                warn!(slot = self.changing.slot, %reason, "could not restart the encoder to apply a changed limit; carrying on as before");
                true
            }
        }
    }

    /// Restarts the stream sized to `fit`, whose frame limit holds from the restart on; on an
    /// error the stream carries on at its own fit and limit.
    async fn restart(
        &self,
        format: VideoFormat,
        fit: Fit,
        divisor: u32,
    ) -> Result<StreamInfo, String> {
        let sink = self.changing.sink.clone();
        let (limit, before) = (client_limit(&fit), client_limit(&self.fit));
        // Inside the lock, so a switch of display meanwhile starts its stream at the right limit.
        self.changing
            .exclusive(move |stream| {
                sink.set_client_limit(limit);
                let restarted = stream.restart(format, fit, divisor);
                if restarted.is_err() {
                    sink.set_client_limit(before);
                }
                restarted
            })
            .await
            .unwrap_or_else(|| Err("the restart panicked".to_owned()))
    }

    /// Tells the client of the stream it has now. False once the session is gone.
    async fn changed(&mut self, restarted: StreamInfo) -> bool {
        if restarted == *self.changing.info.borrow() {
            return true;
        }
        info!(
            slot = self.changing.slot,
            format = restarted.format.name(),
            width = restarted.width,
            height = restarted.height,
            fps = restarted.fps,
            "the stream changed"
        );
        self.changing.changed(restarted).await
    }

    async fn refuse(&self, reason: String) -> bool {
        warn!(slot = self.changing.slot, %reason, "could not stream the video the client asked for");
        self.changing
            .tell(HostMessage::VideoRefused {
                slot: self.changing.slot,
                reason,
            })
            .await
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
