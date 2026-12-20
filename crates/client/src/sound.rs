//! Session sound. The device stream can change while the playout and its statistics carry on.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use deskstream_audio::{DevicePlayout, Failed, KeepOpen, SOUND_CHANNELS};
use deskstream_net::{SessionClock, SoundPacket};
use tokio::sync::mpsc;

use crate::settings::SoundDelay;
use crate::stats::{SoundState, SoundSummary};

struct Shared {
    playout: Arc<DevicePlayout>,
    /// A stream is playing; the playout outlives each device.
    open: AtomicBool,
    muted: AtomicBool,
}

/// The sound of a session, for the threads that show it and mute it.
#[derive(Clone)]
pub struct Sound(Arc<Shared>);

impl Sound {
    fn new(playout: Arc<DevicePlayout>) -> Self {
        Self(Arc::new(Shared {
            playout,
            open: AtomicBool::new(false),
            muted: AtomicBool::new(false),
        }))
    }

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

    /// Stops queued sound immediately on mute. `set_sound` tells the host whether to send.
    pub fn toggle_mute(&self, set_sound: impl FnOnce(bool)) -> bool {
        let muted = !self.0.muted.fetch_xor(true, Ordering::AcqRel);
        if muted && let Some(playout) = self.0.playout.lock().as_mut() {
            playout.stop();
        }
        set_sound(!muted);
        muted
    }

    fn push(&self, packet: SoundPacket) {
        let now_us = self.0.playout.now_us();
        let mut playout = self.0.playout.lock();
        // Check under the lock so a packet waiting behind stop cannot refill the queue.
        if !self.0.muted.load(Ordering::Acquire)
            && let Some(playout) = playout.as_mut()
        {
            playout.push(packet.seq, &packet.data, packet.captured_us, now_us);
        }
    }

    /// Holds sound back to play with a picture that takes `latency_us` from the host's screen.
    pub fn sync_to(&self, latency_us: u64) {
        if let Some(playout) = self.0.playout.lock().as_mut() {
            playout.sync_to(Some(latency_us));
        }
    }

    /// When the first of the host's sound reached the speaker.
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
    pub fn start<S>(
        runtime: &tokio::runtime::Handle,
        mut packets: mpsc::Receiver<SoundPacket>,
        clock: Arc<SessionClock>,
        delay: SoundDelay,
        mut open: impl FnMut(Arc<DevicePlayout>, Failed) -> Result<S> + Send + 'static,
    ) -> Result<Self> {
        let sound = Sound::new(DevicePlayout::new(
            SOUND_CHANNELS,
            delay.margin_us(),
            move || clock.now_us(),
        ));
        let device = {
            let (playout, opened) = (Arc::clone(&sound.0.playout), Arc::clone(&sound.0));
            KeepOpen::start(
                "deskstream-sound",
                "sound",
                move |failed| open(Arc::clone(&playout), failed),
                move |open| opened.open.store(open, Ordering::Release),
            )
            .context("could not start the sound thread")?
        };
        let feeder = {
            let sound = sound.clone();
            runtime.spawn(async move {
                while let Some(packet) = packets.recv().await {
                    sound.push(packet);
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

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use deskstream_audio::{Encoder, FRAME_SAMPLES, MARGIN_US, SAMPLE_RATE, SOUND_BITRATE};

    use super::*;

    #[tokio::test]
    async fn opening_and_losing_a_device_preserves_session_sound() {
        let (tx, packets) = mpsc::channel(1);
        let (opened, mut devices) = mpsc::unbounded_channel();
        let speaker = Speaker::start(
            &tokio::runtime::Handle::current(),
            packets,
            Arc::new(SessionClock::new()),
            SoundDelay::Lowest,
            move |playout, failed| {
                playout.start(SAMPLE_RATE, SOUND_CHANNELS)?;
                opened.send((playout, failed)).unwrap();
                Ok(())
            },
        )
        .unwrap();
        let sound = speaker.sound().clone();
        tokio::time::timeout(Duration::from_secs(5), async {
            let (first, failed) = devices.recv().await.unwrap();
            while sound.state() == SoundState::NoDevice {
                tokio::task::yield_now().await;
            }
            assert!(matches!(sound.state(), SoundState::Playing(_)));
            tx.send(packet(0)).await.unwrap();
            while sound.summary().unwrap().received == 0 {
                tokio::task::yield_now().await;
            }
            failed.report("unplugged");
            let (second, _) = devices.recv().await.unwrap();
            assert!(Arc::ptr_eq(&first, &second));
            assert_eq!(sound.summary().unwrap().received, 1);
            drop(speaker);
            tx.closed().await;
            assert_eq!(sound.state(), SoundState::NoDevice);
        })
        .await
        .unwrap();
    }

    fn packet(seq: u32) -> SoundPacket {
        SoundPacket {
            seq,
            data: bytes::Bytes::new(),
            captured_us: None,
        }
    }

    #[test]
    fn mute_stops_playout_and_tells_the_host_when_to_send() {
        let device = DevicePlayout::new(SOUND_CHANNELS, MARGIN_US, || 0);
        let sound = Sound::new(device.clone());
        assert_eq!(sound.state(), SoundState::NoDevice);
        device.start(SAMPLE_RATE, SOUND_CHANNELS).unwrap();
        sound.0.open.store(true, Ordering::Release);
        assert!(matches!(sound.state(), SoundState::Playing(_)));

        let mut encoder = Encoder::new(SOUND_CHANNELS, SOUND_BITRATE).unwrap();
        let mut seq = 0;
        encoder
            .push(
                &[0.25; FRAME_SAMPLES * SOUND_CHANNELS * 5],
                Instant::now(),
                |data, _| {
                    sound.push(SoundPacket {
                        data: bytes::Bytes::copy_from_slice(data),
                        ..packet(seq)
                    });
                    seq += 1;
                },
            )
            .unwrap();
        let mut samples = [0.0; FRAME_SAMPLES * SOUND_CHANNELS];
        device.fill(&mut samples, 0);
        assert!(device.lock().as_ref().unwrap().playing());

        let mut sent = Vec::new();
        assert!(sound.toggle_mute(|on| sent.push(on)));
        assert_eq!(sent, [false]);
        assert_eq!(sound.state(), SoundState::Muted);
        assert!(!device.lock().as_ref().unwrap().playing());
        device.fill(&mut samples, 0);
        assert!(samples.iter().all(|&sample| sample == 0.0));
        sound.push(packet(seq));
        assert_eq!(sound.summary().unwrap().received, u64::from(seq));
        assert!(!sound.toggle_mute(|on| sent.push(on)));
        assert_eq!(sent, [false, true]);
        assert!(matches!(sound.state(), SoundState::Playing(_)));
        sound.push(packet(seq + 1));
        assert_eq!(sound.summary().unwrap().received, u64::from(seq + 1));
    }

    #[test]
    fn a_packet_already_arriving_cannot_refill_a_muted_playout() {
        let (arrived, waiting) = std::sync::mpsc::channel();
        let device = DevicePlayout::new(SOUND_CHANNELS, MARGIN_US, move || {
            arrived.send(()).unwrap();
            0
        });
        device.start(SAMPLE_RATE, SOUND_CHANNELS).unwrap();
        let sound = Sound::new(device.clone());
        std::thread::scope(|scope| {
            let mut locked = device.lock();
            let feeder = scope.spawn(|| sound.push(packet(0)));
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            // Finish a mute while the packet is waiting for the playout.
            sound.0.muted.store(true, Ordering::Release);
            locked.as_mut().unwrap().stop();
            drop(locked);
            feeder.join().unwrap();
        });
        assert_eq!(sound.summary().unwrap().received, 0);
    }
}
