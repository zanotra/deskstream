//! Display capture with ScreenCaptureKit, feeding each complete frame straight to the encoder on
//! the capture's own queue. The Mac's sound comes from a process tap instead (`sound`).

use std::ptr;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use block2::RcBlock;
use deskstream_net::FrameSink;
use deskstream_proto::control::DisplayId;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained};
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

const START_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(2);

pub struct OutputIvars {
    display: CGDirectDisplayID,
    encoder: Arc<Encoder>,
    sink: FrameSink,
    /// Set as the capture is dropped. A stream that failed to stop keeps calling, and what it
    /// sends belongs to a stream that is gone: a frame for the encoder replaced, or a stop that
    /// would end the session. Held while either is handed over, so none is midway once it is set.
    closed: Mutex<bool>,
}

impl OutputIvars {
    fn closed(&self) -> MutexGuard<'_, bool> {
        self.closed.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class adds no Drop.
    #[unsafe(super(NSObject))]
    #[name = "DeskstreamCaptureOutput"]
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
            if kind != SCStreamOutputType::Screen || !frame_complete(sample) {
                return;
            }
            let closed = self.ivars().closed();
            if *closed {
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
            let ivars = self.ivars();
            let closed = ivars.closed();
            if *closed {
                return;
            }
            warn!(error = %error.localizedDescription(), display = ivars.display, "the capture stopped");
            report_stopped(ivars.display, &ivars.sink);
        }
    }
);

/// Tells `sink` that nothing captures `display` any more, and whether that is because it went
/// away.
pub fn report_stopped(display: CGDirectDisplayID, sink: &FrameSink) {
    if super::display::is_online(display) {
        sink.capture_stopped();
    } else {
        sink.display_gone(DisplayId(display));
    }
}

impl CaptureOutput {
    fn new(display: CGDirectDisplayID, encoder: Arc<Encoder>, sink: FrameSink) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars {
            display,
            encoder,
            sink,
            closed: Mutex::new(false),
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
    output: Retained<CaptureOutput>,
    format: Format,
    _queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: SCStream may be updated and stopped from any thread; the guard only does that and
// releases it.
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
#[derive(Clone, Copy)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// How often the display refreshes, 0 when it does not say.
    pub refresh_hz: f64,
    /// The pixels' layout as a Core Video four-character code.
    pub pixel_format: u32,
    /// Draw the pointer into the video, for when the client cannot draw it itself.
    pub shows_cursor: bool,
}

/// ScreenCaptureKit's settings for `format`, with the colours `encoder` signals.
fn configuration(format: &Format, encoder: &Encoder) -> Retained<SCStreamConfiguration> {
    // SAFETY: plain property access on an object this function owns.
    unsafe {
        let config = SCStreamConfiguration::new();
        config.setWidth(format.width as usize);
        config.setHeight(format.height as usize);
        config.setPixelFormat(format.pixel_format);
        if matches!(encoder, Encoder::Software(_)) {
            config.setColorMatrix(objc2_core_graphics::kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
        }
        // Left in the display's own colour space: converting it to sRGB here cost about 1.9 ms a
        // frame at 2560x1440.
        let (value, timescale) = crate::sizing::capture_interval(format.fps, format.refresh_hz);
        config.setMinimumFrameInterval(CMTime::new(value, timescale));
        // Few buffers: a frame waiting in a queue is latency.
        config.setQueueDepth(3);
        config.setShowsCursor(format.shows_cursor);
        config
    }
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
        ..
    } = format;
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
        let config = configuration(&format, &encoder);
        let output = CaptureOutput::new(display, encoder, sink);
        // `Capture` keeps `output` alive for as long as the stream can call it.
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &config,
            Some(ProtocolObject::from_ref(&*output)),
        );
        let queue_attr = DispatchQueueAttr::with_qos_class(
            DispatchQueueAttr::SERIAL,
            DispatchQoS::UserInteractive,
            0,
        );
        let queue = DispatchQueue::new("com.zanotra.deskstream.capture", Some(&queue_attr));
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
        wait_for(
            |block| stream.startCaptureWithCompletionHandler(Some(block)),
            START_TIMEOUT,
        )
        .map_err(|error| format!("could not start capturing the display: {error}"))?;
        let pixel_format = String::from_utf8_lossy(&pixel_format.to_be_bytes()).into_owned();
        info!(
            width,
            height, fps, pixel_format, shows_cursor, "capture started"
        );
        Ok(Capture {
            stream,
            output,
            format,
            _queue: queue,
        })
    }
}

impl Capture {
    /// Goes on at `fps`. On an error it may be at either rate.
    pub fn change_rate(&mut self, fps: u32) -> Result<(), String> {
        let format = Format { fps, ..self.format };
        let config = configuration(&format, &self.output.ivars().encoder);
        // SAFETY: updating a started stream; the handler only reports the outcome.
        wait_for(
            |block| unsafe {
                self.stream
                    .updateConfiguration_completionHandler(&config, Some(block));
            },
            UPDATE_TIMEOUT,
        )?;
        self.format = format;
        info!(fps, "the capture's rate changed");
        Ok(())
    }
}

impl Drop for Capture {
    /// Once this returns no frame reaches the encoder, whether or not the stream stopped.
    fn drop(&mut self) {
        // Released before stopping, which may wait on a callback that wants it.
        *self.output.ivars().closed() = true;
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
