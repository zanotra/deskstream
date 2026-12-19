//! The PC's microphone on the Mac, played into BlackHole's output so that apps can record it as
//! an input device. BlackHole is installed separately; without it the host takes no microphone.
//! ScreenCaptureKit leaves the host's own sound out of the capture, so the voice never echoes
//! back to the PC.

use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use deskstream_audio::{DevicePlayout, Failed, KeepOpen, MARGIN_US, MICROPHONE_CHANNELS};
use deskstream_net::MicrophonePacket;
use tracing::info;

/// BlackHole names its devices by their channel count; any of them takes a mono voice.
const DEVICE_PREFIX: &str = "BlackHole";

fn find() -> Option<cpal::Device> {
    cpal::default_host().output_devices().ok()?.find(|device| {
        device
            .description()
            .is_ok_and(|description| description.name().starts_with(DEVICE_PREFIX))
    })
}

/// Whether the Mac has a BlackHole device to play a microphone into.
pub fn available() -> bool {
    find().is_some()
}

/// Plays a session's microphone until dropped.
pub struct Microphone {
    playout: Arc<DevicePlayout>,
    /// Packets are timed on a clock that starts here.
    epoch: Instant,
    _device: KeepOpen,
}

impl Microphone {
    pub fn start() -> Result<Self> {
        let epoch = Instant::now();
        let playout = DevicePlayout::new(MICROPHONE_CHANNELS, MARGIN_US, move || {
            epoch.elapsed().as_micros() as u64
        });
        let device = {
            let playout = Arc::clone(&playout);
            KeepOpen::start(
                "deskstream-microphone",
                "microphone",
                move |failed| open(&playout, failed),
                |_| {},
            )
            .context("could not start the microphone thread")?
        };
        Ok(Self {
            playout,
            epoch,
            _device: device,
        })
    }

    pub fn push(&self, packet: MicrophonePacket) {
        let captured_us = packet.captured_us_after(self.epoch);
        self.playout
            .push(packet.seq, &packet.data, Some(captured_us));
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        let playout = self.playout.lock();
        let Some(playout) = playout.as_ref() else {
            return;
        };
        let stats = playout.stats();
        let latency = playout.latency();
        let ms = |quantile| latency.value_at_quantile(quantile) as f64 / 1000.0;
        info!(
            packets = stats.received,
            concealed = stats.concealed,
            late = stats.late,
            underruns = stats.underruns,
            latency_median_ms = ms(0.5),
            latency_p95_ms = ms(0.95),
            device_delay_ms = self.playout.device_delay_us().map(|us| us as f64 / 1000.0),
            "microphone ended; latency is from the PC's capture to BlackHole playing it"
        );
    }
}

fn open(playout: &Arc<DevicePlayout>, failed: Failed) -> Result<cpal::Stream> {
    let device = find().context("the Mac has no BlackHole device")?;
    playout
        .play_on(&device, failed, "the microphone")
        .context("could not play into BlackHole")
}
