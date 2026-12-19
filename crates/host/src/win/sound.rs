//! Windows system audio through WASAPI shared-mode loopback on the default render endpoint.
//!
//! Captures whatever Windows mixes to its default output device, converts and resamples it to
//! stereo 48 kHz Opus via [`deskstream_audio::Capture`], and feeds packets into [`AudioSink`].
//! Reopens automatically via [`KeepOpen`] whenever Windows switches the default output device,
//! the endpoint goes away, or its mix format changes.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use deskstream_audio::{Capture, Failed, KeepOpen, SOUND_BITRATE, SOUND_CHANNELS};
use deskstream_net::{AudioSink, EncodedAudio};
use tracing::{debug, info, warn};
use wasapi::{
    AudioClient, Device, DeviceEnumerator, DeviceEventCallbacks, DeviceEventRegistration,
    DeviceState, Direction, Handle, Role, SampleType, StreamMode, WaveFormat, initialize_mta,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};
use windows::core::w;

use crate::windows_audio::{
    SampleFormat, decode_samples, packet_age, peak_amplitude, polling_interval, qpc_to_hns,
    should_reset_capture, ticks_to_duration,
};

/// How long event-driven loopback waits before checking for shutdown or device invalidation.
/// Loopback receives no events while Windows is silent, so a timeout is normal rather than a stall.
const WAIT_MS: u32 = 50;

/// Minimum shared buffer duration (20 ms in 100 ns units) for the polling fallback.
const FALLBACK_BUFFER_HNS: i64 = 200_000;

/// Windows system sound, captured via WASAPI loopback until dropped.
pub struct SoundCapture {
    heard: Arc<Heard>,
    _device: KeepOpen,
}

#[derive(Default)]
struct Heard {
    blocks: AtomicU64,
    /// Loudest sample magnitude, stored as non-negative f32 bits (which order monotonically).
    peak: AtomicU32,
}

impl SoundCapture {
    /// Captures the default Windows output device into `sink`, reopening whenever it changes or
    /// fails.
    pub fn start(sink: AudioSink) -> Result<Self, String> {
        let heard = Arc::new(Heard::default());
        let device = {
            let heard = Arc::clone(&heard);
            KeepOpen::start(
                "deskstream-sound",
                "Windows sound",
                move |failed| LoopbackStream::open(sink.clone(), Arc::clone(&heard), failed),
                |_| {},
            )
            .map_err(|error| format!("could not start the sound thread: {error}"))?
        };
        Ok(Self {
            heard,
            _device: device,
        })
    }
}

impl Drop for SoundCapture {
    fn drop(&mut self) {
        let blocks = self.heard.blocks.load(Ordering::Relaxed);
        let peak = f32::from_bits(self.heard.peak.load(Ordering::Relaxed));
        debug!(blocks, peak, "Windows sound ended");
    }
}

/// One active loopback capture thread on the current default output device.
struct LoopbackStream {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for LoopbackStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            warn!("the Windows sound capture thread panicked");
        }
    }
}

/// Signals [`LoopbackStream::open`] once the device has started capturing.
struct Ready(Option<mpsc::SyncSender<Result<(), String>>>);

impl Ready {
    fn started(&mut self) {
        if let Some(opened) = self.0.take() {
            let _ = opened.send(Ok(()));
        }
    }
}

impl LoopbackStream {
    fn open(sink: AudioSink, heard: Arc<Heard>, failed: Failed) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (opened, open) = mpsc::sync_channel(1);
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("deskstream-sound-device".to_owned())
                .spawn(move || {
                    let _ = initialize_mta();
                    let _mmcss = Mmcss::join();
                    let mut ready = Ready(Some(opened));
                    let ended = LoopbackEndpoint::open(&failed)
                        .and_then(|endpoint| endpoint.run(&sink, &heard, &stop, &mut ready));
                    match (ended, ready.0.take()) {
                        (Err(error), Some(opened)) => {
                            let _ = opened.send(Err(error));
                        }
                        (Err(error), None) => failed.report(error),
                        (Ok(()), Some(opened)) => {
                            let _ = opened.send(Err(
                                "the loopback stream stopped before it started".to_owned(),
                            ));
                        }
                        (Ok(()), None) => {}
                    }
                })
                .map_err(|error| format!("could not start the sound device thread: {error}"))?
        };
        let stream = Self {
            stop,
            thread: Some(thread),
        };
        match open.recv() {
            Ok(Ok(())) => Ok(stream),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("the sound device thread ended while opening".to_owned()),
        }
    }
}

enum Timing {
    Events(Handle),
    Polling(Duration),
}

impl Timing {
    fn name(&self) -> &'static str {
        match self {
            Self::Events(_) => "events",
            Self::Polling(_) => "polling",
        }
    }

    fn wait(&self, stop: &AtomicBool) {
        match self {
            Self::Events(event) => {
                // Timeouts are expected when Windows is silent; the caller checks `stop` and
                // polls `get_next_packet_size` to catch device invalidation.
                let _ = event.wait_for_event(WAIT_MS);
            }
            Self::Polling(interval) => {
                if !stop.load(Ordering::Acquire) {
                    std::thread::sleep(*interval);
                }
            }
        }
    }
}

struct LoopbackEndpoint {
    client: AudioClient,
    timing: Timing,
    device_name: String,
    rate: u32,
    channels: usize,
    frame_bytes: usize,
    sample_format: SampleFormat,
    _watch: DeviceEventRegistration,
}

impl LoopbackEndpoint {
    fn open(failed: &Failed) -> Result<Self, String> {
        let enumerator = DeviceEnumerator::new()
            .map_err(|error| format!("could not open the WASAPI device enumerator: {error}"))?;
        let opened_id: Arc<OnceLock<String>> = Arc::new(OnceLock::new());
        // Register before querying the default endpoint so a switch in between is not missed.
        let mut callbacks = DeviceEventCallbacks::new();
        {
            let changed = failed.clone();
            callbacks.set_default_device_callback(move |switched, role, _| {
                if switched == Direction::Render && role == Role::Console {
                    changed.report("Windows switched the default output device");
                }
            });
        }
        {
            let changed = failed.clone();
            let opened_id = Arc::clone(&opened_id);
            callbacks.set_device_state_callback(move |id, state| {
                if opened_id.get().is_some_and(|opened| opened == &id)
                    && state != DeviceState::Active
                {
                    changed.report("the default output device went away");
                }
            });
        }
        let watch = enumerator
            .register_notification_callback(callbacks)
            .map_err(|error| format!("could not watch Windows output devices: {error}"))?;

        let device = enumerator
            .get_default_device(Direction::Render)
            .map_err(|error| format!("Windows has no default output device: {error}"))?;
        let id = device
            .get_id()
            .map_err(|error| format!("could not read the output device id: {error}"))?;
        let _ = opened_id.set(id);
        let device_name = device
            .get_friendlyname()
            .unwrap_or_else(|_| "default output".to_owned());

        let (client, timing, mix, sample_format) = init_loopback_client(&device)?;
        let rate = mix.get_samplespersec();
        let channels = usize::from(mix.get_nchannels());
        let frame_bytes = mix.get_blockalign() as usize;
        if rate < 8_000
            || channels == 0
            || frame_bytes != channels * sample_format.bytes_per_sample()
        {
            return Err(format!(
                "invalid WASAPI mix format: {rate} Hz, {channels} channels, {frame_bytes} bytes/frame"
            ));
        }

        Ok(Self {
            client,
            timing,
            device_name,
            rate,
            channels,
            frame_bytes,
            sample_format,
            _watch: watch,
        })
    }

    fn run(
        self,
        sink: &AudioSink,
        heard: &Heard,
        stop: &AtomicBool,
        ready: &mut Ready,
    ) -> Result<(), String> {
        let mut encoder = Capture::new(self.rate, self.channels, SOUND_CHANNELS, SOUND_BITRATE)
            .map_err(|error| format!("could not start the sound encoder: {error}"))?;
        let capture_client = self
            .client
            .get_audiocaptureclient()
            .map_err(|error| format!("could not open the WASAPI capture client: {error}"))?;
        let clock = self.client.get_audioclock().ok();
        let clock_frequency = clock
            .as_ref()
            .and_then(|clock| clock.get_frequency().ok())
            .unwrap_or(0);

        self.client
            .start_stream()
            .map_err(|error| format!("could not start WASAPI loopback capture: {error}"))?;
        info!(
            device = %self.device_name,
            rate = self.rate,
            channels = self.channels,
            format = ?self.sample_format,
            mode = self.timing.name(),
            "capturing Windows sound"
        );
        ready.started();

        let mut raw = Vec::new();
        let mut samples = Vec::new();
        let mut has_pushed = false;
        let mut last_end: Option<Instant> = None;
        let mut warned_encode = false;

        while !stop.load(Ordering::Acquire) {
            while !stop.load(Ordering::Acquire) {
                let Some(frames) = capture_client
                    .get_next_packet_size()
                    .map_err(|error| format!("could not check captured sound: {error}"))?
                else {
                    break;
                };
                if frames == 0 {
                    break;
                }
                let needed = frames as usize * self.frame_bytes;
                if raw.len() < needed {
                    raw.resize(needed, 0);
                }
                let (read, info) = capture_client
                    .read_from_device(&mut raw[..needed])
                    .map_err(|error| format!("could not read captured sound: {error}"))?;
                if read == 0 {
                    continue;
                }
                let now = Instant::now();
                let clock_position = if info.flags.timestamp_error || info.timestamp == 0 {
                    clock
                        .as_ref()
                        .and_then(|clock| clock.get_position().ok())
                        .map_or(0, |(pos, _)| pos)
                } else {
                    0
                };
                let age = packet_age(
                    info.flags.timestamp_error,
                    info.timestamp,
                    qpc_hns(),
                    clock_position,
                    clock_frequency,
                    info.index,
                    self.rate,
                );
                let captured_at = now.checked_sub(age).unwrap_or(now);

                let byte_len = read as usize * self.frame_bytes;
                decode_samples(&raw[..byte_len], self.sample_format, &mut samples);
                heard.blocks.fetch_add(1, Ordering::Relaxed);
                let peak = peak_amplitude(&samples);
                heard.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);

                if !sink.is_closed() {
                    if should_reset_capture(
                        has_pushed,
                        info.flags.data_discontinuity,
                        last_end,
                        captured_at,
                    ) && let Err(error) = encoder.reset()
                    {
                        debug!(%error, "could not reset the sound encoder after a gap");
                    }
                    let encoded = encoder.push(&samples, captured_at, |data, at| {
                        sink.push(EncodedAudio {
                            data: Bytes::copy_from_slice(data),
                            captured_at: at,
                        });
                    });
                    match encoded {
                        Ok(()) => has_pushed = true,
                        Err(error) if !warned_encode => {
                            warn!(%error, "could not encode Windows sound");
                            warned_encode = true;
                        }
                        Err(error) => debug!(%error, "could not encode Windows sound"),
                    }
                    last_end = Some(
                        captured_at + ticks_to_duration(u64::from(read), u64::from(self.rate)),
                    );
                }
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            self.timing.wait(stop);
        }

        let _ = self.client.stop_stream();
        Ok(())
    }
}

/// Opens a shared-mode loopback `AudioClient` on `device` using its native mix format.
/// Prefers event-driven timing and falls back to polling if a driver rejects event loopback.
fn init_loopback_client(
    device: &Device,
) -> Result<(AudioClient, Timing, WaveFormat, SampleFormat), String> {
    let mut client = device
        .get_iaudioclient()
        .map_err(|error| format!("could not activate the output device audio client: {error}"))?;
    let mix = client
        .get_mixformat()
        .map_err(|error| format!("could not read the output device mix format: {error}"))?;
    let is_float = mix
        .get_subformat()
        .map_err(|error| format!("unsupported output device subformat: {error}"))?
        == SampleType::Float;
    let sample_format = SampleFormat::from_pcm(
        is_float,
        mix.get_bitspersample(),
        mix.get_validbitspersample(),
    )?;
    let default_period_hns = client
        .get_device_period()
        .map(|(default_period, _)| default_period)
        .unwrap_or(100_000);

    // Loopback requires the render endpoint's mix format without autoconversion.
    let event_init = client
        .initialize_client(
            &mix,
            Direction::Capture,
            StreamMode::EventsShared {
                autoconvert: false,
                buffer_duration_hns: 0,
            },
            None,
        )
        .and_then(|()| client.set_get_eventhandle());
    match event_init {
        Ok(event) => Ok((client, Timing::Events(event), mix, sample_format)),
        Err(event_error) => {
            debug!(
                %event_error,
                "event-driven WASAPI loopback failed; falling back to polling"
            );
            // A failed IAudioClient cannot be initialized a second time.
            let mut client = device.get_iaudioclient().map_err(|error| {
                format!("could not reactivate the output device audio client: {error}")
            })?;
            client
                .initialize_client(
                    &mix,
                    Direction::Capture,
                    StreamMode::PollingShared {
                        autoconvert: false,
                        buffer_duration_hns: default_period_hns.max(FALLBACK_BUFFER_HNS),
                    },
                    None,
                )
                .map_err(|error| format!("could not initialize WASAPI loopback: {error}"))?;
            Ok((
                client,
                Timing::Polling(polling_interval(default_period_hns)),
                mix,
                sample_format,
            ))
        }
    }
}

/// Current performance counter in 100-nanosecond units, matching WASAPI capture timestamps.
fn qpc_hns() -> u64 {
    let (mut count, mut frequency) = (0i64, 0i64);
    // SAFETY: plain reads into locals; both always succeed on Windows XP and later.
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    qpc_to_hns(count, frequency)
}

/// Raises the capture thread into MMCSS's "Pro Audio" class so a busy PC does not starve it.
struct Mmcss(Option<HANDLE>);

impl Mmcss {
    fn join() -> Self {
        let mut index = 0;
        // SAFETY: constant task name string and local index pointer.
        match unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) } {
            Ok(handle) => Self(Some(handle)),
            Err(error) => {
                debug!(%error, "the sound capture thread runs at normal priority");
                Self(None)
            }
        }
    }
}

impl Drop for Mmcss {
    fn drop(&mut self) {
        if let Some(handle) = self.0 {
            // SAFETY: handle returned by AvSetMmThreadCharacteristicsW on this thread.
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}
