//! The Mac's sound on the PC's default output device, through WASAPI. A thread of its own opens
//! the device, and opens the new default when Windows switches it or the device goes away. The
//! playout carries over, so its numbers cover the whole session.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self as std_mpsc, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, OutputCallbackInfo};
use macstream_audio::{Playout, SOUND_CHANNELS};
use macstream_net::client::InputSender;
use macstream_net::{SessionClock, SoundPacket};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::stats::{SoundState, SoundSummary};

/// How long to wait before trying a device that failed to open again.
const RETRY: Duration = Duration::from_secs(1);

/// Whether Windows has a device to play sound on, so a session asks for sound only then.
pub fn has_output() -> bool {
    cpal::default_host().default_output_device().is_some()
}

struct Shared {
    /// None until a device opened, since the playout converts to the device's rate.
    playout: Mutex<Option<Playout>>,
    /// A stream is playing; the playout outlives each device.
    open: AtomicBool,
    muted: AtomicBool,
    /// What WASAPI last said the device adds after taking sound, in microseconds; 0 before
    /// any.
    device_delay_us: AtomicU64,
    clock: Arc<SessionClock>,
    input: InputSender,
}

impl Shared {
    fn playout(&self) -> MutexGuard<'_, Option<Playout>> {
        // The playout stays usable after a panic elsewhere; at worst a packet is lost.
        self.playout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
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
        match self.0.playout().as_ref() {
            Some(playout) => SoundState::Playing(playout.stats()),
            None => SoundState::NoDevice,
        }
    }

    /// Mutes or unmutes and says which. Muted, the Mac stops sending and what is queued stops
    /// at once.
    pub fn toggle_mute(&self) -> bool {
        let muted = !self.0.muted.fetch_xor(true, Ordering::AcqRel);
        if muted && let Some(playout) = self.0.playout().as_mut() {
            playout.stop();
        }
        self.0.input.set_sound(!muted);
        muted
    }

    /// Holds sound back to play with a picture that takes `latency_us` from the Mac's screen.
    pub fn sync_to(&self, latency_us: u64) {
        if let Some(playout) = self.0.playout().as_mut() {
            playout.sync_to(Some(latency_us));
        }
    }

    pub fn summary(&self) -> Option<SoundSummary> {
        let playout = self.0.playout();
        let playout = playout.as_ref()?;
        let delay_us = self.0.device_delay_us.load(Ordering::Relaxed);
        Some(SoundSummary::new(
            &playout.stats(),
            playout.latency(),
            (delay_us > 0).then_some(delay_us),
        ))
    }
}

/// Plays a session's sound until dropped.
pub struct Speaker {
    sound: Sound,
    events: std_mpsc::Sender<Event>,
    device: Option<JoinHandle<()>>,
    feeder: tokio::task::JoinHandle<()>,
}

enum Event {
    /// The stream opened as this generation failed and must be opened again.
    Failed(u64, cpal::Error),
    Quit,
}

impl Speaker {
    pub fn start(
        runtime: &tokio::runtime::Handle,
        mut packets: mpsc::Receiver<SoundPacket>,
        clock: Arc<SessionClock>,
        input: InputSender,
    ) -> Result<Self> {
        let sound = Sound(Arc::new(Shared {
            playout: Mutex::new(None),
            open: AtomicBool::new(false),
            muted: AtomicBool::new(false),
            device_delay_us: AtomicU64::new(0),
            clock,
            input,
        }));
        let (events, received) = std_mpsc::channel();
        let device = {
            let shared = Arc::clone(&sound.0);
            let events = events.clone();
            std::thread::Builder::new()
                .name("macstream-sound".into())
                .spawn(move || keep_open(&shared, &events, &received))
                .context("could not start the sound thread")?
        };
        let feeder = {
            let shared = Arc::clone(&sound.0);
            runtime.spawn(async move {
                while let Some(packet) = packets.recv().await {
                    let mut playout = shared.playout();
                    // Checked under the lock, so no packet slips in after a mute stopped the
                    // playout.
                    if shared.muted.load(Ordering::Acquire) {
                        continue;
                    }
                    if let Some(playout) = playout.as_mut() {
                        let now_us = shared.clock.now_us();
                        playout.push(packet.seq, &packet.data, packet.captured_us, now_us);
                    }
                }
            })
        };
        Ok(Self {
            sound,
            events,
            device: Some(device),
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
        // Fails only when the thread already ended.
        let _ = self.events.send(Event::Quit);
        if let Some(device) = self.device.take()
            && device.join().is_err()
        {
            warn!("the sound thread panicked");
        }
    }
}

/// Opens the default device and keeps a stream playing on it until told to quit.
fn keep_open(
    shared: &Arc<Shared>,
    events: &std_mpsc::Sender<Event>,
    received: &std_mpsc::Receiver<Event>,
) {
    let mut failing = false;
    for current in 0u64.. {
        let stream = match open(shared, events.clone(), current) {
            Ok(stream) => Some(stream),
            // Said once, not every retry.
            Err(error) if failing => {
                debug!("still no sound: {error:#}");
                None
            }
            Err(error) => {
                warn!("no sound until a device opens: {error:#}");
                None
            }
        };
        failing = stream.is_none();
        shared.open.store(stream.is_some(), Ordering::Release);
        let next = loop {
            let event = if stream.is_some() {
                received.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                received.recv_timeout(RETRY)
            };
            match event {
                // A stream that failed before it was replaced may still report.
                Ok(Event::Failed(from, _)) if from != current => {}
                Ok(Event::Failed(_, error)) => {
                    warn!("sound stopped ({error}); opening the default device again");
                    break true;
                }
                Err(RecvTimeoutError::Timeout) => break true,
                Ok(Event::Quit) | Err(RecvTimeoutError::Disconnected) => break false,
            }
        };
        shared.open.store(false, Ordering::Release);
        drop(stream);
        if !next {
            return;
        }
    }
}

fn open(
    shared: &Arc<Shared>,
    events: std_mpsc::Sender<Event>,
    generation: u64,
) -> Result<cpal::Stream> {
    let device = cpal::default_host()
        .default_output_device()
        .context("Windows has no sound output device")?;
    let config = device
        .default_output_config()
        .context("could not read the output device's format")?
        .config();
    let (rate, channels) = (config.sample_rate, usize::from(config.channels));
    {
        let mut playout = shared.playout();
        match playout.as_mut() {
            Some(playout) => playout.set_device(rate, channels)?,
            None => *playout = Some(Playout::new(SOUND_CHANNELS, rate, channels)?),
        }
    }
    let feed = Arc::clone(shared);
    // Shared mode converts float samples to the device's format, so the stream always takes f32.
    let stream = device
        .build_output_stream(
            config,
            move |out: &mut [f32], info: &OutputCallbackInfo| {
                let timestamp = info.timestamp();
                let delay = timestamp.playback.duration_since(timestamp.callback);
                let delay_us = delay.as_micros() as u64;
                feed.device_delay_us.store(delay_us, Ordering::Relaxed);
                let now_us = feed.clock.now_us();
                match feed.playout().as_mut() {
                    Some(playout) => playout.pull(out, now_us, delay_us),
                    None => out.fill(0.0),
                }
            },
            move |error: cpal::Error| match error.kind() {
                // The stream plays on through these.
                ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied | ErrorKind::Xrun => {
                    debug!("sound: {error}");
                }
                _ => {
                    // Fails only once the sound thread quit.
                    let _ = events.send(Event::Failed(generation, error));
                }
            },
            None,
        )
        .context("could not open the output device")?;
    stream.play().context("could not start the output device")?;
    debug!(rate, channels, "sound plays on the default device");
    Ok(stream)
}
