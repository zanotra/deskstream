//! The device's sound on the output chosen in Settings, or the PC's default, through WASAPI. It
//! opens again when Windows switches the default it follows, or the chosen output goes away or
//! comes back. The playout carries over, so its numbers cover the whole session.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use deskstream_audio::{DevicePlayout, KeepOpen, SOUND_CHANNELS};
use deskstream_net::client::InputSender;
use deskstream_net::{SessionClock, SoundPacket};
use tokio::sync::mpsc;

use super::wasapi;
use crate::settings::{AudioDevice, DeviceList, SoundDelay};
use crate::stats::{SoundState, SoundSummary};

/// Whether Windows has a device to play sound on, so a session asks for sound only then.
pub fn has_output() -> bool {
    wasapi::has_default(::wasapi::Direction::Render)
}

/// Starts probing the output device `which`, unless its verdict is known, so the session's
/// stream need not once connected.
pub fn prepare(verdicts: &wasapi::Verdicts, which: &AudioDevice) {
    verdicts.warm(::wasapi::Direction::Render, which.clone());
}

/// The outputs to choose from, by id and name.
pub fn outputs() -> Result<DeviceList> {
    wasapi::devices(::wasapi::Direction::Render)
}

struct Shared {
    playout: Arc<DevicePlayout>,
    /// A stream is playing; the playout outlives each device.
    open: AtomicBool,
    muted: AtomicBool,
    input: InputSender,
}

/// The sound of a session, for the threads that show it and mute it.
#[derive(Clone)]
pub struct Sound(Arc<Shared>);

impl Sound {
    pub fn state(&self) -> SoundState {
        if self.0.muted.load(Ordering::Acquire) {
            return SoundState::Muted;
        }
        if !self.0.open.load(Ordering::Acquire) {
            return SoundState::NoDevice;
        }
        match self.0.playout.lock().as_ref() {
            Some(playout) => SoundState::Playing(playout.stats()),
            None => SoundState::NoDevice,
        }
    }

    /// Mutes or unmutes and says which. Muted, the device stops sending and what is queued stops
    /// at once.
    pub fn toggle_mute(&self) -> bool {
        let muted = !self.0.muted.fetch_xor(true, Ordering::AcqRel);
        if muted && let Some(playout) = self.0.playout.lock().as_mut() {
            playout.stop();
        }
        self.0.input.set_sound(!muted);
        muted
    }

    /// Holds sound back to play with a picture that takes `latency_us` from the device's screen.
    pub fn sync_to(&self, latency_us: u64) {
        if let Some(playout) = self.0.playout.lock().as_mut() {
            playout.sync_to(Some(latency_us));
        }
    }

    /// When the first of the device's sound reached the speaker.
    pub fn first_heard(&self) -> Option<std::time::Instant> {
        self.0.playout.first_heard()
    }

    pub fn summary(&self) -> Option<SoundSummary> {
        let playout = self.0.playout.lock();
        let playout = playout.as_ref()?;
        Some(SoundSummary::new(
            &playout.stats(),
            playout.latency(),
            self.0.playout.device_delay_us(),
        ))
    }
}

/// Plays a session's sound until dropped.
pub struct Speaker {
    sound: Sound,
    _device: KeepOpen,
    feeder: tokio::task::JoinHandle<()>,
}

impl Speaker {
    pub fn start(
        runtime: &tokio::runtime::Handle,
        mut packets: mpsc::Receiver<SoundPacket>,
        clock: Arc<SessionClock>,
        input: InputSender,
        verdicts: wasapi::Verdicts,
        which: AudioDevice,
        delay: SoundDelay,
    ) -> Result<Self> {
        let sound = Sound(Arc::new(Shared {
            playout: DevicePlayout::new(SOUND_CHANNELS, delay.margin_us(), move || clock.now_us()),
            open: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            input,
        }));
        let device = {
            let (playout, opened) = (Arc::clone(&sound.0.playout), Arc::clone(&sound.0));
            KeepOpen::start(
                "deskstream-sound",
                "sound",
                move |failed| {
                    wasapi::render(
                        Arc::clone(&playout),
                        which.clone(),
                        verdicts.clone(),
                        failed,
                        "sound",
                    )
                    .context("could not play on the output device")
                },
                move |open| opened.open.store(open, Ordering::Release),
            )
            .context("could not start the sound thread")?
        };
        let feeder = {
            let shared = Arc::clone(&sound.0);
            runtime.spawn(async move {
                while let Some(packet) = packets.recv().await {
                    let now_us = shared.playout.now_us();
                    let mut playout = shared.playout.lock();
                    // Checked under the lock, so no packet slips in after a mute stopped the
                    // playout.
                    if shared.muted.load(Ordering::Acquire) {
                        continue;
                    }
                    if let Some(playout) = playout.as_mut() {
                        playout.push(packet.seq, &packet.data, packet.captured_us, now_us);
                    }
                }
            })
        };
        Ok(Self {
            sound,
            _device: device,
            feeder,
        })
    }

    pub fn sound(&self) -> &Sound {
        &self.sound
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        self.feeder.abort();
    }
}
