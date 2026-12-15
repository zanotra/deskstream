//! This PC's default microphone, through WASAPI, to the Mac. The device opens again on the new
//! default when Windows switches it or the device goes away. Each block the device hands over is
//! encoded and sent from its callback, so the voice waits on no other thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use cpal::InputCallbackInfo;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use macstream_audio::{Capture, Failed, KeepOpen, MICROPHONE_BITRATE, MICROPHONE_CHANNELS};
use macstream_net::MicrophoneSender;
use tracing::{debug, warn};

use crate::stats::MicrophoneState;

/// Whether Windows has a microphone, so a session offers one only then.
pub fn has_input() -> bool {
    cpal::default_host().default_input_device().is_some()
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
    pub fn start(sender: MicrophoneSender) -> Result<Self> {
        let microphone = Microphone(Arc::new(Shared {
            sender,
            open: AtomicBool::new(false),
            unmuted_us: AtomicU64::new(0),
            epoch: Instant::now(),
        }));
        let device = {
            let (shared, opened) = (Arc::clone(&microphone.0), Arc::clone(&microphone.0));
            KeepOpen::start(
                "macstream-microphone",
                "microphone",
                move |failed| open(&shared, failed),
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

fn open(shared: &Arc<Shared>, failed: Failed) -> Result<cpal::Stream> {
    let device = cpal::default_host()
        .default_input_device()
        .context("Windows has no microphone")?;
    let config = device
        .default_input_config()
        .context("could not read the microphone's format")?
        .config();
    let (rate, channels) = (config.sample_rate, usize::from(config.channels));
    let mut capture = Capture::new(rate, channels, MICROPHONE_CHANNELS, MICROPHONE_BITRATE)?;
    let feed = Arc::clone(shared);
    let mut warned = false;
    // The unmute this stream last started from.
    let mut resumed_us = 0;
    // Shared mode hands over float samples, whatever the device's own format.
    let stream = device
        .build_input_stream(
            config,
            move |samples: &[f32], info: &InputCallbackInfo| {
                let unmuted_us = feed.unmuted_us.load(Ordering::Acquire);
                if unmuted_us == MUTED {
                    return;
                }
                let timestamp = info.timestamp();
                let age = timestamp.callback.duration_since(timestamp.capture);
                let now = Instant::now();
                let captured_at = now.checked_sub(age).unwrap_or(now);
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
                let sent = send();
                match sent {
                    Ok(()) => {}
                    // Said once: a failing encoder fails every block.
                    Err(error) if !warned => {
                        warn!(%error, "could not encode the microphone");
                        warned = true;
                    }
                    Err(error) => debug!(%error, "could not encode the microphone"),
                }
            },
            move |error| failed.cpal("microphone", &error),
            None,
        )
        .context("could not open the microphone")?;
    stream.play().context("could not start the microphone")?;
    debug!(
        rate,
        channels, "the microphone captures from the default device"
    );
    Ok(stream)
}
