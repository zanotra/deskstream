//! Restarting the encoder while a session runs: in the video the client asks for, when it
//! makes frames larger than the client's decoder takes, and when the platform's limits change.

use std::time::Duration;

use deskstream_proto::control::{Fit, HostMessage, VideoFormat};
use tokio::time::Instant;
use tracing::warn;

use crate::host::common_formats;
use crate::streams::Controller;

/// How far frames too large for the client may push the bitrate down. Below a quarter the
/// Mac's encoder drops frames instead of making them smaller.
const MAX_BITRATE_DIVISOR: u32 = 4;
/// How long to wait before another keyframe when no setting makes frames fit the client's decoder.
const KEYFRAME_RETRY: Duration = Duration::from_secs(1);

pub(crate) struct Video {
    pub retry: Option<Instant>,
    encodable: Vec<VideoFormat>,
    /// What the stream is sized to.
    fit: Fit,
    divisor: u32,
    /// The 4:2:0 format to fall back to, if the client takes one and the stream is not in it.
    fallback: Option<VideoFormat>,
}

impl Video {
    pub fn new(encodable: Vec<VideoFormat>, formats: &[VideoFormat], fit: Fit) -> Self {
        Self {
            encodable,
            fallback: fallback(formats),
            fit,
            divisor: 1,
            retry: None,
        }
    }
}

impl Controller {
    /// Halve the bitrate, then try full-rate 4:2:0, then halve down to a quarter.
    pub async fn shrink(&mut self, bytes: usize) {
        let limit = self.sink.frame_limit();
        let stream = self.current();
        let (format, next_divisor) = match self.video.fallback {
            Some(format) if self.video.divisor > 1 && stream.format.full_chroma() => (format, 1),
            _ => (
                stream.format,
                (self.video.divisor * 2).min(MAX_BITRATE_DIVISOR),
            ),
        };
        if (format, next_divisor) == (stream.format, self.video.divisor) {
            warn!(
                slot = self.slot,
                bytes, limit, "dropped a frame too large for the client's decoder"
            );
            self.video.retry = Some(Instant::now() + KEYFRAME_RETRY);
            return;
        }
        warn!(
            slot = self.slot,
            bytes,
            limit,
            from = stream.format.name(),
            to = format.name(),
            bitrate_divisor = next_divisor,
            "a frame was too large for the client's decoder; restarting the encoder"
        );
        match self.restart(format, self.video.fit, next_divisor).await {
            Ok(()) => self.video.divisor = next_divisor,
            Err(reason) => {
                warn!(slot = self.slot, %reason, "could not restart the encoder; carrying on as before");
                if format != stream.format {
                    self.video.fallback = None;
                }
                self.video.retry = Some(Instant::now() + KEYFRAME_RETRY);
            }
        }
    }

    /// Moves the stream to the first of `asked` this machine encodes, sized to `fit`.
    pub async fn want(&mut self, asked: &[VideoFormat], fit: Fit) {
        let formats = common_formats(asked, &self.video.encodable);
        if formats.is_empty() {
            let reason = format!(
                "the host encodes {} and the client asked for {}",
                VideoFormat::names(&self.video.encodable),
                VideoFormat::names(asked)
            );
            return self.refuse(reason).await;
        }
        // As at the start of a session, the first that has a working encoder; the stream's own
        // format at its own fit needs no restart, though the client hears why the ones before it
        // failed.
        let mut failed = Vec::new();
        let current = self.current().format;
        for &format in &formats {
            if format == current && fit == self.video.fit {
                self.video.fallback = fallback(&formats);
                if !failed.is_empty() {
                    self.refuse(failed.join("; ")).await;
                }
                return;
            }
            match self.restart(format, fit, self.video.divisor).await {
                Ok(()) => {
                    self.video.fallback = fallback(&formats);
                    self.video.fit = fit;
                    return;
                }
                Err(reason) => {
                    warn!(slot = self.slot, format = format.name(), %reason, "could not restart the encoder");
                    failed.push(format!("{}: {reason}", format.name()));
                }
            }
        }
        self.refuse(failed.join("; ")).await
    }

    /// Restarts the stream in its format, fit and bitrate, for the platform to apply its limits
    /// now.
    pub async fn refit(&mut self) {
        let format = self.current().format;
        if let Err(reason) = self
            .restart(format, self.video.fit, self.video.divisor)
            .await
        {
            warn!(slot = self.slot, %reason, "could not restart the encoder to apply a changed limit; carrying on as before");
        }
    }

    /// Restarts the stream sized to `fit`, whose frame limit holds from the restart on; on an
    /// error the stream carries on at its own fit and limit.
    async fn restart(&mut self, format: VideoFormat, fit: Fit, divisor: u32) -> Result<(), String> {
        let sink = self.sink.clone();
        self.change(None, move |stream| {
            sink.restart_with_limit(&fit, || stream.restart(format, fit, divisor))
        })
        .await
    }

    async fn refuse(&self, reason: String) {
        warn!(slot = self.slot, %reason, "could not stream the video the client asked for");
        self.tell(HostMessage::VideoRefused {
            slot: self.slot,
            reason,
        })
        .await
    }
}

fn fallback(formats: &[VideoFormat]) -> Option<VideoFormat> {
    formats.iter().copied().find(|format| !format.full_chroma())
}
