//! The PC's sound devices through WASAPI in shared mode, the default or one chosen in Settings, at the shortest period the
//! device's engine offers (IAudioClient3), so little sound waits in Windows' buffers. A device
//! without that, or that does not keep its rate there when first probed with silence, keeps its
//! default period. Each stream runs on a thread of its own, raised to
//! MMCSS "Pro Audio", and reports through [`Failed`] when the device goes away, Windows
//! switches the default it follows, or the chosen device it stood in for comes back, so the
//! keeper opens the right one.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use deskstream_audio::{DevicePlayout, Failed};
use tracing::{debug, info, warn};
use wasapi::{
    AudioCaptureClient, AudioClient, AudioRenderClient, DeviceEnumerator, DeviceEventCallbacks,
    DeviceEventRegistration, DeviceState, Direction, Handle, Role, SampleType, StreamMode,
    TimingMode, WaveFormat, initialize_mta,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};
use windows::core::w;

use crate::data::Data;
use crate::periods::Periods;
use crate::settings::{AudioDevice, DeviceList};

/// Periods a render stream at its shortest period keeps queued: one playing and one ready, so a
/// late wake-up still finds sound queued. Hardware kept two 2.7 ms periods without running dry.
/// At its default period a stream keeps its whole buffer full, as other apps do: two 10 ms
/// periods would save only the 2 ms past them.
const RENDER_PERIODS: u32 = 2;
/// How long a wait for the device may take before the thread checks whether to stop.
const WAIT_MS: u32 = 200;
/// Waits in a row without the device asking, after which it counts as gone.
const STALLED_WAITS: u32 = 10;
/// How long a device at its shortest period moves silence before its rate is judged, and how
/// far off the rate it may be. SteelSeries Sonar's virtual devices take a fifth more than their
/// rate there (1.195 measured) while keeping it at their default period; hardware stays within a
/// quarter percent. Counting from a wake-up to a wake-up, the count is off by at most a period
/// at each end, 2 to 3 ms at the periods seen, so 200 ms judges to within 3%.
const PROBE: Duration = Duration::from_millis(200);
const RATE_TOLERANCE: f64 = 0.05;

/// How long a stream waits for a probe under way on another thread before keeping the
/// default period. A probe takes its 200 ms and the time to open the device.
const PROBE_WAIT: Duration = Duration::from_secs(3);

/// Which devices keep their rate at their shortest period, from the client's data and this
/// session's probes. The session's streams share it, so each device is probed once and a stream
/// waits for a probe already under way.
#[derive(Clone)]
pub struct Verdicts(Arc<Shared>);

struct Shared {
    /// By device id.
    known: Mutex<Vec<(String, Verdict)>>,
    /// Signalled when a probe settles or gives up.
    settled: Condvar,
    /// What the client's data holds, saved again with each new verdict. Locked apart from
    /// `known`, so a slow disk does not hold up a stream waiting for a verdict.
    stored: Mutex<Periods>,
    data: Data,
}

#[derive(Clone, Copy, PartialEq)]
enum Verdict {
    Probing,
    Kept(bool),
}

/// What is known of whether a device keeps its rate at its shortest period.
enum Known {
    Kept(bool),
    /// Nothing yet: the holder probes it.
    Unprobed(Claim),
}

impl Verdicts {
    /// Starts from the verdicts in `data` that still hold.
    pub fn load(data: &Data) -> Self {
        let stored = data.periods().unwrap_or_else(|error| {
            // Every device is probed again.
            warn!("{error:#}");
            Periods::default()
        });
        let known = stored
            .fresh(SystemTime::now())
            .map(|(id, kept)| (id.to_owned(), Verdict::Kept(kept)))
            .collect();
        Self(Arc::new(Shared {
            known: Mutex::new(known),
            settled: Condvar::new(),
            stored: Mutex::new(stored),
            data: data.clone(),
        }))
    }

    /// What is known of device `id`, after waiting for a probe of it under way elsewhere.
    fn known(&self, id: &str) -> Result<Known> {
        let since = Instant::now();
        let mut waited = false;
        let mut table = lock(&self.0.known);
        let known = loop {
            match table.iter().find(|(known, _)| known == id) {
                Some(&(_, Verdict::Kept(kept))) => break Known::Kept(kept),
                None => {
                    table.push((id.to_owned(), Verdict::Probing));
                    break Known::Unprobed(Claim {
                        verdicts: self.clone(),
                        id: id.to_owned(),
                    });
                }
                Some((_, Verdict::Probing)) => {
                    waited = true;
                    let Some(left) = PROBE_WAIT.checked_sub(since.elapsed()) else {
                        warn!(
                            wait_ms = since.elapsed().as_secs_f64() * 1e3,
                            "the stream stopped waiting for the device's probe"
                        );
                        bail!("its probe under way did not finish");
                    };
                    table = self
                        .0
                        .settled
                        .wait_timeout(table, left)
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .0;
                }
            }
        };
        if waited {
            info!(
                wait_ms = since.elapsed().as_secs_f64() * 1e3,
                "the stream waited for the device's probe"
            );
        }
        Ok(known)
    }

    /// Probes the device a stream in `direction` will open, on a thread of its own, unless its
    /// verdict is known, so the stream finds it, or waits for it, rather than probing while
    /// sound waits.
    pub fn warm(&self, direction: Direction, which: AudioDevice) {
        let verdicts = self.clone();
        let warming = std::thread::Builder::new()
            .name("deskstream-probe".to_owned())
            .spawn(move || {
                com();
                let _mmcss = Mmcss::join();
                if let Err(error) = verdicts.warm_device(direction, &which) {
                    debug!(%error, "could not probe the device ahead of its stream");
                }
            });
        if let Err(error) = warming {
            debug!(%error, "could not start the probe thread");
        }
    }

    fn warm_device(&self, direction: Direction, which: &AudioDevice) -> Result<()> {
        let enumerator = DeviceEnumerator::new()?;
        let device = match chosen(&enumerator, which) {
            Some(device) => device,
            None => enumerator.get_default_device(direction)?,
        };
        let Known::Unprobed(claim) = self.known(&device.get_id()?)? else {
            return Ok(());
        };
        let kept = {
            let client = device.get_iaudioclient()?;
            let mix = client.get_mixformat()?;
            let (client, _, shorter) = low_latency(client, &mix)?;
            // Set even when unused: an event-driven client released without one can take
            // seconds to let go.
            let event = client.set_get_eventhandle()?;
            // Its shortest period is its default, which it runs at for every app.
            !shorter || judge(&client, &event, &mix, direction)?
            // The client goes before the verdict, so the stream waiting for it opens the
            // engine alone.
        };
        claim.settle(kept);
        Ok(())
    }
}

/// The right to probe a device. Dropped unsettled, as when the probe fails, the device is left
/// unprobed so the next open tries again.
struct Claim {
    verdicts: Verdicts,
    id: String,
}

impl Claim {
    fn settle(self, kept: bool) {
        if let Some((_, verdict)) = lock(&self.verdicts.0.known)
            .iter_mut()
            .find(|(id, _)| *id == self.id)
        {
            *verdict = Verdict::Kept(kept);
        }
        self.verdicts.0.settled.notify_all();
        let mut stored = lock(&self.verdicts.0.stored);
        stored.record(&self.id, kept, SystemTime::now());
        if let Err(error) = self.verdicts.0.data.set_periods(&stored) {
            // The next session probes the device again.
            warn!("could not keep the device's verdict: {error:#}");
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        lock(&self.verdicts.0.known)
            .retain(|(id, verdict)| *id != self.id || *verdict != Verdict::Probing);
        self.verdicts.0.settled.notify_all();
    }
}

/// Whether Windows has a default device in `direction`. Asked on a thread of its own, so the
/// caller's thread keeps the COM model it has or will choose.
pub fn has_default(direction: Direction) -> bool {
    std::thread::spawn(move || {
        com();
        DeviceEnumerator::new()
            .and_then(|enumerator| enumerator.get_default_device(direction))
            .is_ok()
    })
    .join()
    .unwrap_or(false)
}

/// The device chosen in Settings when it is plugged in and enabled.
fn chosen(enumerator: &DeviceEnumerator, which: &AudioDevice) -> Option<::wasapi::Device> {
    let AudioDevice::Chosen { id, name } = which else {
        return None;
    };
    let device = enumerator.get_device(id).ok()?;
    let active = device.get_state().ok() == Some(DeviceState::Active);
    if !active {
        info!(device = %name, "the chosen device is not there; using the default");
    }
    active.then_some(device)
}

/// The devices in `direction` Windows has plugged in and enabled, by id and name.
pub fn devices(direction: Direction) -> Result<DeviceList> {
    std::thread::spawn(move || {
        com();
        let collection = DeviceEnumerator::new()?.get_device_collection(direction)?;
        let mut devices = Vec::new();
        for device in &collection {
            let device = device?;
            devices.push((device.get_id()?, device.get_friendlyname()?));
        }
        anyhow::Ok(devices)
    })
    .join()
    .map_err(|_| anyhow!("listing the sound devices crashed"))?
}

/// A stream running on its own thread until dropped.
pub struct Stream {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            warn!("a sound stream's thread panicked");
        }
    }
}

/// The device's format as the stream exchanges it: interleaved 32-bit floats.
#[derive(Clone, Copy, Debug)]
pub struct Format {
    pub rate: u32,
    pub channels: usize,
}

/// Plays `playout` on the output device `which` until the stream is dropped.
pub fn render(
    playout: Arc<DevicePlayout>,
    which: AudioDevice,
    verdicts: Verdicts,
    failed: Failed,
    what: &'static str,
) -> Result<Stream> {
    run(
        Direction::Render,
        which,
        verdicts,
        failed,
        what,
        move |device, stop, ready| device.render(&playout, stop, ready),
    )
}

/// Captures the input device `which` until the stream is dropped. `start` makes, for the
/// device's format, what takes each block with when its first sample was captured.
pub fn capture<B>(
    start: impl FnOnce(Format) -> Result<B> + Send + 'static,
    which: AudioDevice,
    verdicts: Verdicts,
    failed: Failed,
    what: &'static str,
) -> Result<Stream>
where
    B: FnMut(&[f32], Instant),
{
    run(
        Direction::Capture,
        which,
        verdicts,
        failed,
        what,
        move |device, stop, ready| {
            let block = start(device.format)?;
            device.capture(block, stop, ready)
        },
    )
}

/// Tells [`run`] the stream started, once its device plays or captures.
struct Ready(Option<mpsc::SyncSender<Result<()>>>);

impl Ready {
    fn started(&mut self) {
        if let Some(opened) = self.0.take() {
            // `run` waits for this answer.
            let _ = opened.send(Ok(()));
        }
    }
}

/// Opens the device `which` in `direction` on a new thread and runs `stream` there. Returns
/// once the stream started, or with why it did not, so a device that never starts is retried
/// at the keeper's pace rather than reported as open.
fn run(
    direction: Direction,
    which: AudioDevice,
    verdicts: Verdicts,
    failed: Failed,
    what: &'static str,
    stream: impl FnOnce(Device, &AtomicBool, &mut Ready) -> Result<()> + Send + 'static,
) -> Result<Stream> {
    let stop = Arc::new(AtomicBool::new(false));
    let (opened, open) = mpsc::sync_channel(1);
    let thread = {
        let stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name(format!("deskstream-{what}-device"))
            .spawn(move || {
                com();
                let _mmcss = Mmcss::join();
                let mut ready = Ready(Some(opened));
                let ended =
                    Device::open(direction, &which, &verdicts, &failed).and_then(|device| {
                        info!(
                            rate = device.format.rate,
                            channels = device.format.channels,
                            period_frames = device.period,
                            low_latency = device.low_latency,
                            "{what} opened its device"
                        );
                        stream(device, &stop, &mut ready)
                    });
                // Sends fail only if `run` stopped waiting, which it does not.
                match (ended, ready.0.take()) {
                    (Err(error), Some(opened)) => {
                        let _ = opened.send(Err(error));
                    }
                    (Err(error), None) => failed.report(format!("{error:#}")),
                    (Ok(()), Some(opened)) => {
                        let _ = opened.send(Err(anyhow!("the stream stopped before it started")));
                    }
                    (Ok(()), None) => {}
                }
            })
            .context("could not start the device thread")?
    };
    let stream = Stream {
        stop,
        thread: Some(thread),
    };
    match open.recv() {
        Ok(Ok(())) => Ok(stream),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(anyhow!("the device thread ended while opening")),
    }
}

/// An initialized client on a device, and the watch for it changing.
struct Device {
    client: AudioClient,
    event: Handle,
    wave: WaveFormat,
    format: Format,
    /// Frames between the device's wake-ups.
    period: u32,
    /// Opened at a period shorter than the engine's default.
    low_latency: bool,
    _watch: DeviceEventRegistration,
}

impl Device {
    fn open(
        direction: Direction,
        which: &AudioDevice,
        verdicts: &Verdicts,
        failed: &Failed,
    ) -> Result<Self> {
        let enumerator = DeviceEnumerator::new()?;
        // Watched before the device is looked up, so a change in between is not missed. Set
        // once the lookup knows whether the stream follows the default.
        let follows_default = Arc::new(AtomicBool::new(true));
        let mut callbacks = DeviceEventCallbacks::new();
        let (changed, following) = (failed.clone(), Arc::clone(&follows_default));
        callbacks.set_default_device_callback(move |switched, role, _| {
            if switched == direction && role == Role::Console && following.load(Ordering::Acquire) {
                changed.report("Windows switched the default device");
            }
        });
        if let AudioDevice::Chosen { id: wanted, .. } = which {
            let (changed, following, wanted) =
                (failed.clone(), Arc::clone(&follows_default), wanted.clone());
            callbacks.set_device_state_callback(move |id, state| {
                if id != wanted {
                    return;
                }
                let active = state == DeviceState::Active;
                if active == following.load(Ordering::Acquire) {
                    changed.report(if active {
                        "the chosen device came back"
                    } else {
                        "the chosen device went away"
                    });
                }
            });
        }
        let watch = enumerator.register_notification_callback(callbacks)?;
        let device = match chosen(&enumerator, which) {
            Some(device) => {
                follows_default.store(false, Ordering::Release);
                device
            }
            None => enumerator
                .get_default_device(direction)
                .context("Windows has no default device")?,
        };
        let id = device.get_id()?;
        let client = device.get_iaudioclient()?;
        let mix = client.get_mixformat()?;
        let shortest = shortest(client, &mix, verdicts, &id, direction)
            .map(|(client, event, period, shorter)| (client, event, mix.clone(), period, shorter));
        let (client, event, wave, period, low_latency) = match shortest {
            Ok(opened) => opened,
            Err(error) => {
                debug!(%error, "the device keeps its default period");
                let (client, wave, period) = default_period(&device, &mix, direction)?;
                let event = client.set_get_eventhandle()?;
                (client, event, wave, period, false)
            }
        };
        let format = Format {
            rate: wave.get_samplespersec(),
            channels: usize::from(wave.get_nchannels()),
        };
        Ok(Self {
            client,
            event,
            wave,
            format,
            period,
            low_latency,
            _watch: watch,
        })
    }

    /// Waits for the device to ask, or says to stop.
    fn wait(&self, stop: &AtomicBool) -> Result<bool> {
        let mut waits = 0;
        loop {
            if stop.load(Ordering::Acquire) {
                return Ok(false);
            }
            if self.event.wait_for_event(WAIT_MS).is_ok() {
                return Ok(!stop.load(Ordering::Acquire));
            }
            waits += 1;
            if waits == STALLED_WAITS {
                bail!("the device stopped asking for sound");
            }
        }
    }

    fn render(self, playout: &DevicePlayout, stop: &AtomicBool, ready: &mut Ready) -> Result<()> {
        let Format { rate, channels } = self.format;
        playout.start(rate, channels)?;
        let render = self.client.get_audiorenderclient()?;
        let clock = self.client.get_audioclock()?;
        let frequency = clock.get_frequency()?;
        let latency = hns(self.client.get_stream_latency()?);
        let buffer = self.client.get_buffer_size()?;
        let target = if self.low_latency {
            (RENDER_PERIODS * self.period).min(buffer)
        } else {
            buffer
        };
        let mut samples = Vec::new();
        let mut bytes = Vec::new();
        let mut written: u64 = 0;
        let mut started = false;
        // Wake-ups that found the device's queue empty, which it filled with silence.
        let mut dry: u64 = 0;
        // The first write fills the queue before the device starts.
        loop {
            let padding = self.client.get_current_padding()?;
            let frames = target.saturating_sub(padding) as usize;
            if started && frames > (self.period + self.period / 2) as usize {
                debug!(
                    frames,
                    padding, "the device took more than a period between wake-ups"
                );
            }
            if frames > 0 {
                // What was written and not yet played, as the device's clock counts it, plus
                // what the device adds after.
                let (position, _) = clock.get_position()?;
                let played = nanos(position, frequency);
                let queued = nanos(written, u64::from(rate));
                let delay = queued.saturating_sub(played) + latency;
                samples.resize(frames * channels, 0.0);
                playout.fill(&mut samples, delay.as_micros() as u64);
                bytes.clear();
                bytes.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
                render.write_to_device(&bytes, None)?;
                written += frames as u64;
            }
            if padding == 0 && started {
                dry += 1;
            }
            if !started {
                self.client.start_stream()?;
                started = true;
                ready.started();
            }
            if !self.wait(stop)? {
                break;
            }
        }
        if dry > 0 {
            warn!(dry, "the device ran out of sound between wake-ups");
        }
        self.client.stop_stream()?;
        Ok(())
    }

    fn capture(
        self,
        mut block: impl FnMut(&[f32], Instant),
        stop: &AtomicBool,
        ready: &mut Ready,
    ) -> Result<()> {
        let capture = self.client.get_audiocaptureclient()?;
        let clock = self.client.get_audioclock()?;
        let frequency = clock.get_frequency()?;
        let rate = u64::from(self.format.rate);
        let frame_bytes = self.wave.get_blockalign() as usize;
        let mut bytes = Vec::new();
        let mut samples = Vec::new();
        self.client.start_stream()?;
        ready.started();
        while self.wait(stop)? {
            while !stop.load(Ordering::Acquire)
                && let Some(frames) = capture.get_next_packet_size()?
                && frames > 0
            {
                bytes.resize(frames as usize * frame_bytes, 0);
                let (read, info) = capture.read_from_device(&mut bytes)?;
                let now = Instant::now();
                let age = if info.flags.timestamp_error {
                    // How far the device has captured past the block's first frame, so a block
                    // that waited behind others still dates from before a mute ended.
                    let (position, _) = clock.get_position()?;
                    nanos(position, frequency).saturating_sub(nanos(info.index, rate))
                } else {
                    // The capture time is on the performance counter, in 100 ns units.
                    hns(qpc_hns().saturating_sub(info.timestamp) as i64)
                };
                let captured_at = now.checked_sub(age).unwrap_or(now);
                samples.clear();
                let (chunks, _) = bytes[..read as usize * frame_bytes].as_chunks::<4>();
                samples.extend(chunks.iter().map(|&sample| f32::from_le_bytes(sample)));
                block(&samples, captured_at);
            }
        }
        self.client.stop_stream()?;
        Ok(())
    }
}

/// `client` initialized at the engine's shortest period, with its event, its period and whether
/// that is shorter than the default, if the device keeps its rate there, probing it first if no
/// one has.
fn shortest(
    client: AudioClient,
    mix: &WaveFormat,
    verdicts: &Verdicts,
    id: &str,
    direction: Direction,
) -> Result<(AudioClient, Handle, u32, bool)> {
    let off_rate = || anyhow!("it moved sound off its rate at its shortest period");
    let claim = match verdicts.known(id)? {
        Known::Kept(true) => None,
        Known::Kept(false) => return Err(off_rate()),
        Known::Unprobed(claim) => Some(claim),
    };
    let (client, period, shorter) = low_latency(client, mix)?;
    let event = client.set_get_eventhandle()?;
    if let Some(claim) = claim {
        // Its shortest period is its default, which it runs at for every app.
        let kept = !shorter
            || judge(&client, &event, mix, direction)
                .context("could not probe its shortest period")?;
        claim.settle(kept);
        if !kept {
            return Err(off_rate());
        }
    }
    Ok((client, event, period, shorter))
}

/// Whether a client just initialized at its shortest period keeps its rate there.
fn judge(
    client: &AudioClient,
    event: &Handle,
    mix: &WaveFormat,
    direction: Direction,
) -> Result<bool> {
    let probing = Instant::now();
    let ratio = probe(client, event, mix, direction)?;
    let kept = (ratio - 1.0).abs() <= RATE_TOLERANCE;
    info!(
        ratio,
        kept,
        probe_ms = probing.elapsed().as_secs_f64() * 1e3,
        "the device's rate at its shortest period"
    );
    Ok(kept)
}

/// How fast a client just initialized at its shortest period moves sound, as a share of its
/// rate: it plays silence, or captures and drops what comes, for [`PROBE`], then stops and
/// empties, so the stream starts afresh after.
fn probe(
    client: &AudioClient,
    event: &Handle,
    wave: &WaveFormat,
    direction: Direction,
) -> Result<f64> {
    let frame_bytes = wave.get_blockalign() as usize;
    let mut buffer = vec![0u8; client.get_buffer_size()? as usize * frame_bytes];
    let mut moved: u64 = 0;
    let mut from: Option<(Instant, u64)> = None;
    let mut started = false;
    enum Side {
        Render(AudioRenderClient),
        Capture(AudioCaptureClient),
    }
    let side = match direction {
        Direction::Render => Side::Render(client.get_audiorenderclient()?),
        Direction::Capture => Side::Capture(client.get_audiocaptureclient()?),
    };
    let ratio = loop {
        match &side {
            Side::Render(render) => {
                let padding = client.get_current_padding()?;
                let space = client.get_buffer_size()? - padding;
                // Fills the buffer: only the rate it drains at counts here.
                render.write_to_device(&buffer[..space as usize * frame_bytes], None)?;
                if started {
                    moved += u64::from(space);
                }
            }
            Side::Capture(capture) => {
                while let Some(frames) = capture.get_next_packet_size()?
                    && frames > 0
                {
                    moved += u64::from(capture.read_from_device(&mut buffer)?.0);
                }
            }
        }
        if !started {
            client.start_stream()?;
            started = true;
        } else {
            let (since, at) = *from.get_or_insert((Instant::now(), moved));
            let elapsed = since.elapsed();
            if elapsed >= PROBE {
                break (moved - at) as f64
                    / elapsed.as_secs_f64()
                    / f64::from(wave.get_samplespersec());
            }
        }
        if event.wait_for_event(WAIT_MS * STALLED_WAITS).is_err() {
            bail!("the device did not ask for sound while it was probed");
        }
    };
    client.stop_stream()?;
    client.reset_stream()?;
    Ok(ratio)
}

/// `client` initialized at the engine's shortest period, which needs the engine's own format.
/// Also says whether that period is shorter than the default.
fn low_latency(mut client: AudioClient, mix: &WaveFormat) -> Result<(AudioClient, u32, bool)> {
    if mix.get_subformat()? != SampleType::Float || mix.get_bitspersample() != 32 {
        bail!("the engine does not mix in 32-bit floats");
    }
    let periods = client.get_shared_mode_engine_period(mix)?;
    client.initialize_shared_audio_stream(mix, TimingMode::Events, periods.min)?;
    Ok((client, periods.min, periods.min < periods.default))
}

/// A client at the device's default period, in floats Windows converts to the engine's format.
fn default_period(
    device: &wasapi::Device,
    mix: &WaveFormat,
    direction: Direction,
) -> Result<(AudioClient, WaveFormat, u32)> {
    let rate = mix.get_samplespersec();
    let wave = WaveFormat::new(
        32,
        32,
        SampleType::Float,
        rate as usize,
        usize::from(mix.get_nchannels()),
        None,
    );
    // A fresh client: one that failed to initialize cannot try again.
    let mut client = device.get_iaudioclient()?;
    client.initialize_client(
        &wave,
        direction,
        StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: 0,
        },
        None,
    )?;
    let (period_hns, _) = client.get_device_period()?;
    let period = (period_hns as u64 * u64::from(rate) / 10_000_000) as u32;
    Ok((client, wave, period))
}

/// `count` ticks of a clock at `per_second`, in u128 since a byte clock's position times 10^9
/// leaves u64 within hours.
fn nanos(count: u64, per_second: u64) -> Duration {
    Duration::from_nanos((u128::from(count) * 1_000_000_000 / u128::from(per_second.max(1))) as u64)
}

/// A duration in WASAPI's 100 ns units.
fn hns(hns: i64) -> Duration {
    Duration::from_nanos(hns.max(0) as u64 * 100)
}

/// The performance counter now, in 100 ns units, as WASAPI stamps captured sound.
fn qpc_hns() -> u64 {
    let (mut count, mut frequency) = (0, 0);
    // SAFETY: plain reads into locals; both always succeed on Windows XP and later.
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    (count as u128 * 10_000_000 / frequency.max(1) as u128) as u64
}

/// Sets COM up on this thread for WASAPI. A thread that already has it in either model keeps
/// it, and either serves.
/// Verdicts stay usable after a panic elsewhere.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn com() {
    let _ = initialize_mta();
}

/// The thread's place in MMCSS's "Pro Audio" class, so a busy PC does not starve it.
struct Mmcss(Option<windows::Win32::Foundation::HANDLE>);

impl Mmcss {
    fn join() -> Self {
        let mut index = 0;
        // SAFETY: a constant task name and somewhere to put the index.
        match unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) } {
            Ok(handle) => Self(Some(handle)),
            Err(error) => {
                debug!(%error, "the sound thread runs at normal priority");
                Self(None)
            }
        }
    }
}

impl Drop for Mmcss {
    fn drop(&mut self) {
        if let Some(handle) = self.0 {
            // SAFETY: the handle MMCSS gave this thread.
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}
