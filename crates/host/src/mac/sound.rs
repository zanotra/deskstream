//! The Mac's sound through a Core Audio process tap: every process's output but the host's own,
//! mixed to stereo by Core Audio and encoded into Opus packets straight from the tap's IO block.
//!
//! Leaving the host out keeps the PC's microphone, which the host plays into BlackHole, from
//! coming back to the PC. A tap needs the System Audio Recording permission; macOS asks once,
//! and only for an app whose Info.plist says why it records (NSAudioCaptureUsageDescription).
//! Refused, the tap runs on and delivers silence, with no error to tell.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use block2::RcBlock;
use bytes::Bytes;
use deskstream_audio::{Capture, Failed, KeepOpen, SOUND_BITRATE, SOUND_CHANNELS};
use deskstream_net::{AudioSink, EncodedAudio};
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_core_audio::{
    AudioConvertHostTimeToNanos, AudioDeviceCreateIOProcIDWithBlock, AudioDeviceDestroyIOProcID,
    AudioDeviceIOProcID, AudioDeviceStart, AudioDeviceStop, AudioGetCurrentHostTime,
    AudioHardwareCreateAggregateDevice, AudioHardwareCreateProcessTap,
    AudioHardwareDestroyAggregateDevice, AudioHardwareDestroyProcessTap,
    AudioObjectAddPropertyListenerBlock, AudioObjectGetPropertyData, AudioObjectID,
    AudioObjectPropertyAddress, AudioObjectRemovePropertyListenerBlock, AudioObjectSetPropertyData,
    CATapDescription, CATapMuteBehavior, kAudioAggregateDeviceIsPrivateKey,
    kAudioAggregateDeviceNameKey, kAudioAggregateDeviceTapAutoStartKey,
    kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey,
    kAudioDevicePropertyBufferFrameSize, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioHardwarePropertyTranslatePIDToProcessObject, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioObjectUnknown,
    kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey, kAudioTapPropertyFormat,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp, AudioTimeStampFlags,
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, kAudioFormatLinearPCM,
};
use objc2_core_foundation::CFDictionary;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSUUID};
use tracing::{debug, info, warn};

/// Frames the tap hands over at a time: 2.7 ms at 48 kHz. Core Audio adds a safety offset of
/// 1024 frames on top whatever the buffer, so a small buffer is most of what can be saved.
const TAP_FRAMES: u32 = 128;

type IoBlock = RcBlock<
    dyn Fn(
        NonNull<AudioTimeStamp>,
        NonNull<AudioBufferList>,
        NonNull<AudioTimeStamp>,
        NonNull<AudioBufferList>,
        NonNull<AudioTimeStamp>,
    ),
>;

/// The Mac's sound, tapped and sent to the session until dropped.
pub struct SoundTap {
    heard: Arc<Heard>,
    _device: KeepOpen,
}

/// What the tap delivered, for telling a refused permission from a quiet Mac at the end.
#[derive(Default)]
struct Heard {
    blocks: AtomicU64,
    /// The loudest sample, as the bits of a non-negative f32, which order as the floats do.
    peak: AtomicU32,
}

impl SoundTap {
    /// Taps the Mac's sound into `sink`, opening the tap again whenever it fails.
    pub fn start(sink: AudioSink) -> Result<Self, String> {
        Self::watched(sink, |_| {})
    }

    /// As [`SoundTap::start`], telling `opened` whether each try opened a tap.
    fn watched(sink: AudioSink, opened: impl Fn(bool) + Send + 'static) -> Result<Self, String> {
        let heard = Arc::new(Heard::default());
        let device = {
            let heard = Arc::clone(&heard);
            KeepOpen::start(
                "deskstream-sound",
                "the Mac's sound",
                move |failed| Tap::open(&sink, &heard, failed),
                opened,
            )
            .map_err(|error| format!("could not start the sound thread: {error}"))?
        };
        Ok(Self {
            heard,
            _device: device,
        })
    }
}

impl Drop for SoundTap {
    fn drop(&mut self) {
        let blocks = self.heard.blocks.load(Ordering::Relaxed);
        let peak = f32::from_bits(self.heard.peak.load(Ordering::Relaxed));
        // A refused permission either stops the tap's IO or feeds it zeros.
        if peak == 0.0 {
            warn!(
                blocks,
                "the Mac's sound was silent for the whole session; if something played, allow \
                 DeskStream Host under System Audio Recording in Privacy & Security"
            );
        } else {
            debug!(blocks, peak, "the Mac's sound ended");
        }
    }
}

/// An open tap and the private aggregate device that reads it, torn down in reverse.
struct Tap {
    tap: AudioObjectID,
    /// 0 until made.
    device: AudioObjectID,
    proc_id: AudioDeviceIOProcID,
    /// Called by Core Audio until the IO proc is destroyed.
    io: Option<IoBlock>,
    listeners: Vec<Listener>,
}

/// A property listener, kept to remove it with the same block and queue it was added with.
struct Listener {
    object: AudioObjectID,
    address: AudioObjectPropertyAddress,
    block: RcBlock<dyn Fn(u32, NonNull<AudioObjectPropertyAddress>)>,
    queue: DispatchRetained<DispatchQueue>,
}

impl Tap {
    fn open(sink: &AudioSink, heard: &Arc<Heard>, failed: Failed) -> Result<Self, String> {
        let process: AudioObjectID = property(
            kAudioObjectSystemObject as AudioObjectID,
            kAudioHardwarePropertyTranslatePIDToProcessObject,
            Some(&(std::process::id() as libc::pid_t)),
        )
        .map_err(|error| format!("could not find the host in Core Audio: {error}"))?;
        // Until Core Audio knows the host it answers with no object, which would exclude nothing.
        if process == kAudioObjectUnknown {
            return Err("Core Audio does not know the host yet".to_owned());
        }
        // SAFETY: plain Objective-C calls on objects this function owns.
        let description = unsafe {
            let excluded = NSArray::from_retained_slice(&[NSNumber::new_u32(process)]);
            let description = CATapDescription::initStereoGlobalTapButExcludeProcesses(
                CATapDescription::alloc(),
                &excluded,
            );
            description.setName(&NSString::from_str("deskstream sound"));
            description.setPrivate(true);
            description.setMuteBehavior(CATapMuteBehavior::Unmuted);
            description
        };
        let mut tap: AudioObjectID = 0;
        // SAFETY: a valid description and somewhere to put the id.
        check(
            unsafe { AudioHardwareCreateProcessTap(Some(&description), &mut tap) },
            "create the process tap",
        )?;
        let mut this = Self {
            tap,
            device: 0,
            proc_id: None,
            io: None,
            listeners: Vec::new(),
        };
        // From here, dropping `this` undoes whatever was set up.
        this.start(&description, sink, heard, failed)?;
        Ok(this)
    }

    fn start(
        &mut self,
        description: &CATapDescription,
        sink: &AudioSink,
        heard: &Arc<Heard>,
        failed: Failed,
    ) -> Result<(), String> {
        let format: AudioStreamBasicDescription =
            property(self.tap, kAudioTapPropertyFormat, None::<&()>)
                .map_err(|error| format!("could not read the tap's format: {error}"))?;
        let layout = Layout::of(&format)?;
        // A new output device can change the tap's rate or channels; the tap opens again at it.
        for (object, selector) in [
            (self.tap, kAudioTapPropertyFormat),
            (
                kAudioObjectSystemObject as AudioObjectID,
                kAudioHardwarePropertyDefaultOutputDevice,
            ),
        ] {
            let failed = failed.clone();
            self.listeners
                .push(Listener::add(object, selector, move || {
                    failed.report("the Mac's sound output changed");
                })?);
        }
        self.device = aggregate_device(description)?;
        // A request: the device may round it, and it says what it took below.
        if let Err(error) =
            set_property(self.device, kAudioDevicePropertyBufferFrameSize, TAP_FRAMES)
        {
            warn!(%error, "the tap keeps its own buffer size");
        }
        let frames =
            property::<u32, ()>(self.device, kAudioDevicePropertyBufferFrameSize, None).ok();
        let capture = Capture::new(layout.rate, layout.channels, SOUND_CHANNELS, SOUND_BITRATE)
            .map_err(|error| format!("could not start the sound encoder: {error}"))?;
        let io = self
            .io
            .insert(io_block(layout, capture, sink.clone(), Arc::clone(heard)));
        // SAFETY: the block lives in `self` until the IO proc is destroyed in `drop`.
        check(
            unsafe {
                AudioDeviceCreateIOProcIDWithBlock(
                    NonNull::from(&mut self.proc_id),
                    self.device,
                    None,
                    RcBlock::as_ptr(io),
                )
            },
            "add the tap's IO block",
        )?;
        // SAFETY: the device and the IO proc made above.
        check(
            unsafe { AudioDeviceStart(self.device, self.proc_id) },
            "start the tap",
        )?;
        info!(
            rate = layout.rate,
            channels = layout.channels,
            frames = ?frames,
            "tapping the Mac's sound"
        );
        Ok(())
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        // SAFETY: each call undoes a step `open` completed, in reverse.
        unsafe {
            if self.proc_id.is_some() {
                AudioDeviceStop(self.device, self.proc_id);
                AudioDeviceDestroyIOProcID(self.device, self.proc_id);
            }
            if self.device != 0 {
                AudioHardwareDestroyAggregateDevice(self.device);
            }
        }
        self.listeners.clear();
        // SAFETY: the tap `open` made.
        unsafe { AudioHardwareDestroyProcessTap(self.tap) };
    }
}

impl Listener {
    fn add(
        object: AudioObjectID,
        selector: u32,
        changed: impl Fn() + 'static,
    ) -> Result<Self, String> {
        let listener = Self {
            object,
            address: address(selector),
            block: RcBlock::new(move |_count: u32, _addresses| changed()),
            queue: DispatchQueue::new(
                "com.zanotra.deskstream.sound-change",
                DispatchQueueAttr::SERIAL,
            ),
        };
        // SAFETY: the block and queue live in the listener, which removes them before going.
        check(
            unsafe {
                AudioObjectAddPropertyListenerBlock(
                    object,
                    NonNull::from(&listener.address),
                    Some(&listener.queue),
                    RcBlock::as_ptr(&listener.block),
                )
            },
            "watch the Mac's sound output",
        )?;
        Ok(listener)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // SAFETY: the same object, address, queue and block the listener was added with.
        unsafe {
            AudioObjectRemovePropertyListenerBlock(
                self.object,
                NonNull::from(&self.address),
                Some(&self.queue),
                RcBlock::as_ptr(&self.block),
            );
        }
    }
}

/// The tap's samples as the IO block finds them.
#[derive(Clone, Copy)]
struct Layout {
    rate: u32,
    channels: usize,
    /// One buffer per channel rather than one interleaved buffer.
    planar: bool,
}

impl Layout {
    fn of(format: &AudioStreamBasicDescription) -> Result<Self, String> {
        let float = format.mFormatFlags & kAudioFormatFlagIsFloat != 0;
        if format.mFormatID != kAudioFormatLinearPCM
            || !float
            || format.mBitsPerChannel != 32
            || format.mChannelsPerFrame == 0
            || format.mSampleRate < 8_000.0
        {
            return Err(format!(
                "the tap gives {} Hz, {} channels, {} bits, flags {:#x}",
                format.mSampleRate,
                format.mChannelsPerFrame,
                format.mBitsPerChannel,
                format.mFormatFlags
            ));
        }
        Ok(Self {
            rate: format.mSampleRate as u32,
            channels: format.mChannelsPerFrame as usize,
            planar: format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0,
        })
    }
}

/// The block Core Audio calls with each buffer of tapped sound, on its real-time IO thread.
fn io_block(layout: Layout, capture: Capture, sink: AudioSink, heard: Arc<Heard>) -> IoBlock {
    // Only the IO thread takes these, one call at a time.
    let state = Mutex::new((capture, Vec::<f32>::new()));
    let warned = AtomicBool::new(false);
    RcBlock::new(
        move |_now: NonNull<AudioTimeStamp>,
              input: NonNull<AudioBufferList>,
              input_time: NonNull<AudioTimeStamp>,
              _output: NonNull<AudioBufferList>,
              _output_time: NonNull<AudioTimeStamp>| {
            // SAFETY: Core Audio passes a valid timestamp for the length of the call.
            let input_time = unsafe { input_time.as_ref() };
            heard.blocks.fetch_add(1, Ordering::Relaxed);
            let mut state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let (capture, scratch) = &mut *state;
            // SAFETY: the list holds `mNumberBuffers` buffers of floats, valid for this call.
            let samples = unsafe { interleave(layout, input, scratch) };
            let peak = samples
                .iter()
                .fold(0f32, |peak, sample| peak.max(sample.abs()));
            heard.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
            if sink.is_closed() {
                return;
            }
            // Both clocks read together, so the age covers any delay in calling the block.
            // SAFETY: a plain clock read.
            let (instant, host_now) = (Instant::now(), unsafe { AudioGetCurrentHostTime() });
            let captured_at = age(host_now, input_time)
                .and_then(|age| instant.checked_sub(age))
                .unwrap_or(instant);
            let sent = capture.push(samples, captured_at, |data, captured_at| {
                sink.push(EncodedAudio {
                    data: Bytes::copy_from_slice(data),
                    captured_at,
                });
            });
            // Said once: a failing encoder fails every block.
            if let Err(error) = sent
                && !warned.swap(true, Ordering::Relaxed)
            {
                warn!(%error, "could not encode the Mac's sound");
            }
        },
    )
}

/// The block's samples, interleaved: as they are, or gathered into `scratch` from planes.
///
/// # Safety
/// `list` must hold `mNumberBuffers` valid buffers of 32-bit floats.
unsafe fn interleave(
    layout: Layout,
    list: NonNull<AudioBufferList>,
    scratch: &mut Vec<f32>,
) -> &[f32] {
    // SAFETY: as the caller promises. The buffers run past the one the struct declares, so they
    // are reached through the list's own pointer rather than a reference to that one.
    let buffers: &[AudioBuffer] = unsafe {
        let list = list.as_ptr();
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*list).mBuffers).cast::<AudioBuffer>(),
            (*list).mNumberBuffers as usize,
        )
    };
    let plane = |index: usize| -> &[f32] {
        match buffers.get(index) {
            // SAFETY: as the caller promises.
            Some(buffer) if !buffer.mData.is_null() => unsafe {
                std::slice::from_raw_parts(
                    buffer.mData.cast::<f32>(),
                    buffer.mDataByteSize as usize / size_of::<f32>(),
                )
            },
            _ => &[],
        }
    };
    if !layout.planar {
        return plane(0);
    }
    let frames = plane(0).len();
    scratch.clear();
    for frame in 0..frames {
        for channel in 0..layout.channels {
            scratch.push(plane(channel).get(frame).copied().unwrap_or_default());
        }
    }
    scratch
}

/// How long before the host time `now` the block's first sample was captured.
fn age(now: u64, captured: &AudioTimeStamp) -> Option<Duration> {
    if !captured.mFlags.contains(AudioTimeStampFlags::HostTimeValid) {
        return None;
    }
    // SAFETY: a pure conversion.
    let nanos = unsafe { AudioConvertHostTimeToNanos(now.saturating_sub(captured.mHostTime)) };
    Some(Duration::from_nanos(nanos))
}

/// A private aggregate device whose only input is the tap `description` made.
fn aggregate_device(description: &CATapDescription) -> Result<AudioObjectID, String> {
    // SAFETY: plain Foundation calls on objects this function owns.
    let dictionary = unsafe {
        let sub_tap = NSDictionary::<NSString, AnyObject>::from_retained_objects(
            &[
                &*key(kAudioSubTapUIDKey),
                &*key(kAudioSubTapDriftCompensationKey),
            ],
            &[any(description.UUID().UUIDString()), number(1)],
        );
        NSDictionary::<NSString, AnyObject>::from_retained_objects(
            &[
                &*key(kAudioAggregateDeviceUIDKey),
                &*key(kAudioAggregateDeviceNameKey),
                &*key(kAudioAggregateDeviceIsPrivateKey),
                &*key(kAudioAggregateDeviceTapAutoStartKey),
                &*key(kAudioAggregateDeviceTapListKey),
            ],
            &[
                any(NSUUID::new().UUIDString()),
                any(NSString::from_str("deskstream sound")),
                number(1),
                number(1),
                any(NSArray::from_retained_slice(&[sub_tap])),
            ],
        )
    };
    let mut device: AudioObjectID = 0;
    // SAFETY: NSDictionary is toll-free bridged to CFDictionary.
    check(
        unsafe {
            let dictionary = &*(Retained::as_ptr(&dictionary).cast::<CFDictionary>());
            AudioHardwareCreateAggregateDevice(dictionary, NonNull::from(&mut device))
        },
        "create the tap's device",
    )?;
    Ok(device)
}

fn address(selector: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// Reads a fixed-size global property, with an optional qualifier.
fn property<T: Copy, Q>(
    object: AudioObjectID,
    selector: u32,
    qualifier: Option<&Q>,
) -> Result<T, String> {
    let address = address(selector);
    // SAFETY: only plain C structs and ids are read, for which zero is a valid value.
    let mut value: T = unsafe { std::mem::zeroed() };
    let mut size = size_of::<T>() as u32;
    let (qualifier_size, qualifier) = match qualifier {
        Some(qualifier) => (
            size_of::<Q>() as u32,
            std::ptr::from_ref(qualifier).cast::<c_void>(),
        ),
        None => (0, std::ptr::null()),
    };
    // SAFETY: `value` has room for `size` bytes, and the qualifier for its size.
    check(
        unsafe {
            AudioObjectGetPropertyData(
                object,
                NonNull::from(&address),
                qualifier_size,
                qualifier,
                NonNull::from(&mut size),
                NonNull::from(&mut value).cast(),
            )
        },
        "read a Core Audio property",
    )?;
    Ok(value)
}

fn set_property<T: Copy>(object: AudioObjectID, selector: u32, value: T) -> Result<(), String> {
    let address = address(selector);
    // SAFETY: `value` is `size_of::<T>()` bytes.
    check(
        unsafe {
            AudioObjectSetPropertyData(
                object,
                NonNull::from(&address),
                0,
                std::ptr::null(),
                size_of::<T>() as u32,
                NonNull::from(&value).cast(),
            )
        },
        "set a Core Audio property",
    )
}

fn key(name: &std::ffi::CStr) -> Retained<NSString> {
    NSString::from_str(&name.to_string_lossy())
}

fn number(value: i32) -> Retained<AnyObject> {
    any(NSNumber::new_i32(value))
}

fn any<T: objc2::Message>(object: Retained<T>) -> Retained<AnyObject> {
    // SAFETY: every Objective-C object is an AnyObject.
    unsafe { Retained::cast_unchecked(object) }
}

fn check(status: i32, what: &str) -> Result<(), String> {
    if status == 0 {
        return Ok(());
    }
    // Core Audio's errors are mostly four characters, such as '!hog'.
    let code: String = status
        .to_be_bytes()
        .iter()
        .map(|&byte| {
            if byte.is_ascii_graphic() {
                byte as char
            } else {
                '.'
            }
        })
        .collect();
    Err(format!("could not {what}: OSStatus {status} ('{code}')"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// Sets the tap and its device up and tears them down, which works without the permission.
    #[test]
    fn the_tap_opens_and_closes() {
        let (sink, _packets) = AudioSink::new();
        let (opened, open) = std::sync::mpsc::channel();
        // Only opens are sent, so a failed try the keeper recovers from is no failure here.
        let tap = SoundTap::watched(sink, move |open| {
            if open {
                // The test may have ended and dropped the receiver.
                let _ = opened.send(());
            }
        })
        .unwrap();
        open.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(tap);
    }

    /// Checks the packets come every 10 ms, soon after their capture. Without System Audio
    /// Recording, which macOS never grants over ssh, the tap delivers nothing; and something
    /// must play throughout, since a tap of a quiet Mac may not run.
    #[test]
    #[ignore = "needs System Audio Recording for the terminal that runs it, and sound playing"]
    fn the_tap_sends_timed_packets_soon_after_capture() {
        let (sink, mut packets) = AudioSink::new();
        let tap = SoundTap::start(sink).unwrap();
        let mut received = Vec::new();
        // Counted from the first packet, as the tap opens on its own thread.
        let waited = Instant::now();
        let (seq, packet) = loop {
            if let Ok(first) = packets.try_recv() {
                break first;
            }
            assert!(waited.elapsed() < Duration::from_secs(2), "no packets");
            std::thread::sleep(Duration::from_millis(2));
        };
        received.push((seq, packet.captured_at, Instant::now()));
        let until = Instant::now() + Duration::from_secs(2);
        // Drained as they come: the session's queue holds only a few.
        while Instant::now() < until {
            while let Ok((seq, packet)) = packets.try_recv() {
                received.push((seq, packet.captured_at, Instant::now()));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(tap);
        assert!((190..=210).contains(&received.len()), "{}", received.len());
        let (first, last) = (received[0].1, received[received.len() - 1].1);
        let spacing = (last - first) / (received.len() as u32 - 1);
        assert!(
            spacing.abs_diff(Duration::from_millis(10)) < Duration::from_micros(200),
            "{spacing:?}"
        );
        let mut ages: Vec<Duration> = received.iter().map(|(_, at, got)| *got - *at).collect();
        ages.sort_unstable();
        let median = ages[ages.len() / 2];
        // 128 frames, Core Audio's 1024-frame safety offset and a 10 ms packet to fill.
        assert!(median < Duration::from_millis(45), "median age {median:?}");
        eprintln!(
            "{} packets, every {spacing:?}, median age {median:?}",
            received.len()
        );
    }
}
