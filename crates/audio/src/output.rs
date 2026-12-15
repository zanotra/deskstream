//! A playout that the network fills and a cpal output stream drains, carried from device to
//! device so its numbers cover a whole session.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use cpal::OutputCallbackInfo;
use cpal::traits::{DeviceTrait, StreamTrait};
use tracing::debug;

use crate::{AudioError, Failed, Playout};

pub struct DevicePlayout {
    channels: usize,
    /// None until a device opened, since the playout converts to the device's rate.
    playout: Mutex<Option<Playout>>,
    /// What the device last said it adds after taking sound, in microseconds; 0 before any.
    delay_us: AtomicU64,
    /// The clock packets' capture times are on.
    now_us: Box<dyn Fn() -> u64 + Send + Sync>,
}

impl DevicePlayout {
    /// A playout of a stream of `channels`, timed by `now_us`.
    pub fn new(channels: usize, now_us: impl Fn() -> u64 + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            channels,
            playout: Mutex::new(None),
            delay_us: AtomicU64::new(0),
            now_us: Box::new(now_us),
        })
    }

    /// The playout, once a device opened.
    pub fn lock(&self) -> MutexGuard<'_, Option<Playout>> {
        // The playout stays usable after a panic elsewhere; at worst a packet is lost.
        self.playout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn now_us(&self) -> u64 {
        (self.now_us)()
    }

    /// Takes a packet as it arrives; before a device opened there is nowhere to play it.
    pub fn push(&self, seq: u32, data: &[u8], captured_us: Option<i64>) {
        let now_us = self.now_us();
        if let Some(playout) = self.lock().as_mut() {
            playout.push(seq, data, captured_us, now_us);
        }
    }

    /// How long after taking sound the device plays it, as it last said.
    pub fn device_delay_us(&self) -> Option<u64> {
        Some(self.delay_us.load(Ordering::Relaxed)).filter(|&delay| delay > 0)
    }

    /// Plays on `device` from now on, starting the playout again at the device's format.
    /// Errors that end the stream go to `failed`, logged as `what`.
    pub fn play_on(
        self: &Arc<Self>,
        device: &cpal::Device,
        failed: Failed,
        what: &'static str,
    ) -> Result<cpal::Stream, AudioError> {
        let config = device.default_output_config()?.config();
        let (rate, channels) = (config.sample_rate, usize::from(config.channels));
        {
            let mut playout = self.lock();
            match playout.as_mut() {
                Some(playout) => playout.set_device(rate, channels)?,
                None => *playout = Some(Playout::new(self.channels, rate, channels)?),
            }
        }
        let feed = Arc::clone(self);
        // WASAPI shared mode and Core Audio both convert float samples to the device's format,
        // so the stream always takes f32.
        let stream = device.build_output_stream(
            config,
            move |out: &mut [f32], info: &OutputCallbackInfo| {
                let timestamp = info.timestamp();
                let delay_us = timestamp
                    .playback
                    .duration_since(timestamp.callback)
                    .as_micros() as u64;
                feed.delay_us.store(delay_us, Ordering::Relaxed);
                let now_us = feed.now_us();
                match feed.lock().as_mut() {
                    Some(playout) => playout.pull(out, now_us, delay_us),
                    None => out.fill(0.0),
                }
            },
            move |error| failed.cpal(what, &error),
            None,
        )?;
        stream.play()?;
        debug!(rate, channels, "{what} plays on {device}");
        Ok(stream)
    }
}
