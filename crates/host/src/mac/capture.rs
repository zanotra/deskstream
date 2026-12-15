//! Display capture with ScreenCaptureKit, feeding each complete frame straight to the encoder on
//! the capture's own queue, and the Mac's sound to its encoder on a queue of its own.

use std::ptr;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use macstream_net::FrameSink;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{CFNumber, CFString};
use objc2_core_graphics::CGDirectDisplayID;
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
};
use tracing::{info, warn};

use super::cf::{SendBox, sample_attachment};
use super::encoder::Encoder;
use super::sound::SoundEncoder;

const START_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

pub struct OutputIvars {
    encoder: Arc<Encoder>,
    sink: FrameSink,
    /// Only its own serial queue calls it while the capture runs; a restart hands it to the next.
    sound: Option<Arc<Mutex<SoundEncoder>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class adds no Drop.
    #[unsafe(super(NSObject))]
    #[name = "MacstreamCaptureOutput"]
    #[ivars = OutputIvars]
    pub struct CaptureOutput;

    unsafe impl NSObjectProtocol for CaptureOutput {}

    unsafe impl SCStreamOutput for CaptureOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind == SCStreamOutputType::Audio {
                if let Some(sound) = &self.ivars().sound {
                    sound
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .encode(sample);
                }
                return;
            }
            if kind != SCStreamOutputType::Screen || !frame_complete(sample) {
                return;
            }
            // SAFETY: a complete screen sample carries its pixel buffer.
            let Some(image) = (unsafe { sample.image_buffer() }) else {
                return;
            };
            // SAFETY: the sample is valid for this callback.
            let presentation = unsafe { sample.presentation_time_stamp() };
            self.ivars().encoder.encode(&image, presentation);
        }
    }

    unsafe impl SCStreamDelegate for CaptureOutput {
        /// Someone stopped sharing from the menu bar, the display went away, or capture failed.
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
            warn!(error = %error.localizedDescription(), "the capture stopped");
            self.ivars().sink.capture_stopped();
        }
    }
);

impl CaptureOutput {
    fn new(
        encoder: Arc<Encoder>,
        sink: FrameSink,
        sound: Option<Arc<Mutex<SoundEncoder>>>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars {
            encoder,
            sink,
            sound,
        });
        // SAFETY: plain NSObject initialisation.
        unsafe { msg_send![super(this), init] }
    }
}

/// ScreenCaptureKit also delivers idle and blank frames when nothing changed; only complete
/// ones carry a new picture.
fn frame_complete(sample: &CMSampleBuffer) -> bool {
    // SAFETY: the frame info keys are NSStrings, toll-free bridged to CFString.
    let key: &CFString = unsafe { &*ptr::from_ref::<NSString>(SCStreamFrameInfoStatus).cast() };
    sample_attachment(sample, key)
        .and_then(|value| value.downcast::<CFNumber>().ok())
        .and_then(|number| number.as_isize())
        .is_some_and(|status| status == SCFrameStatus::Complete.0)
}

pub struct Capture {
    stream: Retained<SCStream>,
    _output: Retained<CaptureOutput>,
    _queue: DispatchRetained<DispatchQueue>,
    /// Present while the Mac's sound is captured.
    sound_queue: Option<DispatchRetained<DispatchQueue>>,
}

impl Capture {
    pub fn captures_sound(&self) -> bool {
        self.sound_queue.is_some()
    }
}

// SAFETY: SCStream may be stopped from any thread; the guard only stops and releases it.
unsafe impl Send for Capture {}

fn error_text(error: *mut NSError) -> Option<String> {
    // SAFETY: a non-null error from a completion handler is a valid NSError.
    unsafe { error.as_ref() }.map(|error| error.localizedDescription().to_string())
}

/// Waits for a completion handler that reports only an optional error.
fn wait_for(
    start: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>),
    timeout: Duration,
) -> Result<(), String> {
    let (done, finished) = mpsc::channel::<Option<String>>();
    let block = RcBlock::new(move |error: *mut NSError| {
        let _ = done.send(error_text(error));
    });
    start(&block);
    match finished.recv_timeout(timeout) {
        Ok(None) => Ok(()),
        Ok(Some(error)) => Err(error),
        Err(_) => Err("ScreenCaptureKit did not answer in time".to_owned()),
    }
}

fn shareable_content() -> Result<Retained<SCShareableContent>, String> {
    let (done, finished) = mpsc::channel::<SendBox<Result<Retained<SCShareableContent>, String>>>();
    let block = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            // SAFETY: the handler's content is valid when non-null; retain it to keep it.
            let result = match unsafe { Retained::retain(content) } {
                Some(content) => Ok(content),
                None => Err(error_text(error).unwrap_or_else(|| "no shareable content".to_owned())),
            };
            let _ = done.send(SendBox(result));
        },
    );
    // SAFETY: the block outlives the call; ScreenCaptureKit copies it.
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    finished
        .recv_timeout(START_TIMEOUT)
        .map_err(|_| "ScreenCaptureKit did not list the displays in time".to_owned())?
        .0
}

/// What the capture produces.
pub struct Format {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// The pixels' layout as a Core Video four-character code.
    pub pixel_format: u32,
    /// Draw the pointer into the video, for when the client cannot draw it itself.
    pub shows_cursor: bool,
    /// Where the Mac's sound goes, when the client takes it.
    pub sound: Option<Arc<Mutex<SoundEncoder>>>,
}

/// Starts capturing `display` into `encoder`, telling `sink` if the capture stops on its own.
pub fn start(
    display: CGDirectDisplayID,
    format: Format,
    encoder: Arc<Encoder>,
    sink: FrameSink,
) -> Result<Capture, String> {
    let Format {
        width,
        height,
        fps,
        pixel_format,
        shows_cursor,
        sound,
    } = format;
    let captures_sound = sound.is_some();
    let content =
        shareable_content().map_err(|error| format!("could not list the displays: {error}"))?;
    // SAFETY: plain property access on the returned content.
    let target = unsafe { content.displays() }
        .iter()
        .find(|candidate| unsafe { candidate.displayID() } == display)
        .ok_or_else(|| "the display to capture is gone".to_owned())?;

    // SAFETY: standard ScreenCaptureKit setup on objects this function owns.
    unsafe {
        let filter = SCContentFilter::initWithDisplay_excludingWindows(
            SCContentFilter::alloc(),
            &target,
            &NSArray::new(),
        );
        let config = SCStreamConfiguration::new();
        config.setWidth(width as usize);
        config.setHeight(height as usize);
        config.setPixelFormat(pixel_format);
        // Left in the display's own colour space: converting it to sRGB here cost about 1.9 ms a
        // frame at 2560x1440.
        config.setMinimumFrameInterval(CMTime::new(1, fps.max(1) as i32));
        // Few buffers: a frame waiting in a queue is latency.
        config.setQueueDepth(3);
        config.setShowsCursor(shows_cursor);
        config.setCapturesAudio(captures_sound);
        if captures_sound {
            config.setSampleRate(macstream_audio::SAMPLE_RATE as isize);
            config.setChannelCount(macstream_audio::SOUND_CHANNELS as isize);
            // The host makes no sound of its own, but the client's microphone may play here.
            config.setExcludesCurrentProcessAudio(true);
        }

        let output = CaptureOutput::new(encoder, sink, sound);
        // `Capture` keeps `output` alive for as long as the stream can call it.
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &config,
            Some(ProtocolObject::from_ref(&*output)),
        );
        let queue = DispatchQueue::new("com.zanotra.macstream.capture", DispatchQueueAttr::SERIAL);
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|error| {
                format!(
                    "could not attach to the capture: {}",
                    error.localizedDescription()
                )
            })?;
        // Sound has its own queue, so it never waits behind a frame being encoded. Without it
        // the session goes on with the screen alone.
        let sound_queue = if captures_sound {
            let queue =
                DispatchQueue::new("com.zanotra.macstream.sound", DispatchQueueAttr::SERIAL);
            match stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Audio,
                Some(&queue),
            ) {
                Ok(()) => Some(queue),
                Err(error) => {
                    warn!(
                        error = %error.localizedDescription(),
                        "streaming without sound: could not attach to the Mac's sound"
                    );
                    None
                }
            }
        } else {
            None
        };
        wait_for(
            |block| stream.startCaptureWithCompletionHandler(Some(block)),
            START_TIMEOUT,
        )
        .map_err(|error| format!("could not start capturing the display: {error}"))?;
        let pixel_format = String::from_utf8_lossy(&pixel_format.to_be_bytes()).into_owned();
        let captures_sound = sound_queue.is_some();
        info!(
            width,
            height, fps, pixel_format, shows_cursor, captures_sound, "capture started"
        );
        Ok(Capture {
            stream,
            _output: output,
            _queue: queue,
            sound_queue,
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: stopping a started stream; the handler only reports the outcome.
        let stopped = wait_for(
            |block| unsafe { self.stream.stopCaptureWithCompletionHandler(Some(block)) },
            STOP_TIMEOUT,
        );
        match stopped {
            Ok(()) => info!("capture stopped"),
            Err(error) => warn!(%error, "capture did not stop cleanly"),
        }
    }
}
