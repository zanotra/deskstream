//! This PC's microphone, the one chosen in Settings or the default, through WASAPI, to the
//! device. It opens again when Windows switches the default it follows, or the chosen microphone
//! goes away or comes back. Each block the device hands over is
//! encoded and sent from its callback, so the voice waits on no other thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use deskstream_audio::{Capture, Failed, KeepOpen, MICROPHONE_BITRATE, MICROPHONE_CHANNELS};
use deskstream_net::MicrophoneSender;
use tracing::{debug, warn};

use super::wasapi::{self, Format};
use crate::settings::{AudioDevice, DeviceList};
use crate::stats::MicrophoneState;

/// Whether Windows has a microphone, so a session offers one only then.
pub fn has_input() -> bool {
    wasapi::has_default(::wasapi::Direction::Capture)
}

/// The microphones to choose from, by id and name.
pub fn inputs() -> Result<DeviceList> {
    wasapi::devices(::wasapi::Direction::Capture)
}

struct Shared {
    sender: MicrophoneSender,
    /// A stream is capturing.
    open: AtomicBool,
    /// [`MUTED`], or the microseconds after `epoch` the microphone was last unmuted. One value
    /// for both, so the callback that sees the mute end also sees when it ended.
    unmuted_us: AtomicU64,
    epoch: Instant,
}

const MUTED: u64 = u64::MAX;

impl Shared {
    fn muted(&self) -> bool {
        self.unmuted_us.load(Ordering::Acquire) == MUTED
    }
}

/// The microphone of a session, for the threads that show it and mute it.
#[derive(Clone)]
pub struct Microphone(Arc<Shared>);

impl Microphone {
    pub fn state(&self) -> MicrophoneState {
        if self.0.muted() {
            MicrophoneState::Muted
        } else if self.0.open.load(Ordering::Acquire) {
            MicrophoneState::On
        } else {
            MicrophoneState::NoDevice
        }
    }

    /// Mutes or unmutes and says which. Muted, nothing captured is sent.
    pub fn toggle_mute(&self) -> bool {
        let now_us = self.0.epoch.elapsed().as_micros() as u64;
        let was = self
            .0
            .unmuted_us
            .update(Ordering::AcqRel, Ordering::Acquire, |unmuted_us| {
                if unmuted_us == MUTED { now_us } else { MUTED }
            });
        was != MUTED
    }
}

/// Sends a session's microphone until dropped.
pub struct MicrophoneCapture {
    microphone: Microphone,
    _device: KeepOpen,
}

impl MicrophoneCapture {
    pub fn start(
        sender: MicrophoneSender,
        verdicts: wasapi::Verdicts,
        which: AudioDevice,
    ) -> Result<Self> {
        let microphone = Microphone(Arc::new(Shared {
            sender,
            open: AtomicBool::new(false),
            unmuted_us: AtomicU64::new(0),
            epoch: Instant::now(),
        }));
        let device = {
            let (shared, opened) = (Arc::clone(&microphone.0), Arc::clone(&microphone.0));
            KeepOpen::start(
                "deskstream-microphone",
                "microphone",
                move |failed| open(&shared, which.clone(), verdicts.clone(), failed),
                move |open| opened.open.store(open, Ordering::Release),
            )
            .context("could not start the microphone thread")?
        };
        Ok(Self {
            microphone,
            _device: device,
        })
    }

    pub fn microphone(&self) -> &Microphone {
        &self.microphone
    }
}

fn open(
    shared: &Arc<Shared>,
    which: AudioDevice,
    verdicts: wasapi::Verdicts,
    failed: Failed,
) -> Result<wasapi::Stream> {
    let feed = Arc::clone(shared);
    let start = move |Format { rate, channels }| {
        let mut capture = Capture::new(rate, channels, MICROPHONE_CHANNELS, MICROPHONE_BITRATE)?;
        debug!(rate, channels, "the microphone captures");
        let mut warned = false;
        // The unmute this stream last started from.
        let mut resumed_us = 0;
        Ok(move |samples: &[f32], captured_at: Instant| {
            let unmuted_us = feed.unmuted_us.load(Ordering::Acquire);
            if unmuted_us == MUTED {
                return;
            }
            let captured_us = captured_at
                .saturating_duration_since(feed.epoch)
                .as_micros();
            let mut send = || {
                // What was pending from before a mute is stale.
                if resumed_us != unmuted_us {
                    resumed_us = unmuted_us;
                    capture.reset()?;
                }
                // Blocks still queued from during the mute began before it ended.
                if captured_us < u128::from(unmuted_us) {
                    return Ok(());
                }
                capture.push(samples, captured_at, |packet, at| {
                    feed.sender.send(packet, at);
                })
            };
            match send() {
                Ok(()) => {}
                // Said once: a failing encoder fails every block.
                Err(error) if !warned => {
                    warn!(%error, "could not encode the microphone");
                    warned = true;
                }
                Err(error) => debug!(%error, "could not encode the microphone"),
            }
        })
    };
    wasapi::capture(start, which, verdicts, failed, "microphone")
        .context("could not open the microphone")
}
