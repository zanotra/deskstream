//! Display capture with ScreenCaptureKit, feeding each complete frame straight to the encoder on
//! the capture's own queue, or through a thread that picks among them for a stream slower than the
//! display. The Mac's sound comes from a process tap instead (`sound`).

use std::ptr;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use block2::RcBlock;
use deskstream_net::FrameSink;
use deskstream_proto::control::DisplayId;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{CFNumber, CFRetained, CFString};
use objc2_core_graphics::CGDirectDisplayID;
use objc2_core_media::{CMClock, CMSampleBuffer, CMTime};
use objc2_core_video::CVImageBuffer;
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
};
use tracing::{info, warn};

use super::cf::{SendBox, sample_attachment};
use super::encoder::Encoder;
use crate::pacing::Slots;

const START_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Takes captured pictures to the encoder, one at a time and in order.
struct Feed {
    encoder: Arc<Encoder>,
    /// Set as the capture is dropped. A stream that failed to stop keeps calling, and what it
    /// sends belongs to a stream that is gone: a frame for the encoder replaced, or a stop that
    /// would end the session. Held while either is handed over, so none is midway once it is set.
    /// Always locked before `next`.
    closed: Mutex<bool>,
    next: Mutex<Next>,
    /// Signalled when `next` changes.
    changed: Condvar,
}

/// The picture to encode next in a stream slower than its display.
struct Next {
    /// None when the stream takes every refresh; its pictures never wait here.
    slots: Option<Slots>,
    /// A newer picture takes the place of one still waiting.
    picture: Option<SendBox<(CFRetained<CVImageBuffer>, CMTime)>>,
    /// Ends the thread.
    ended: bool,
}

/// Now, on the clock of the pictures' stamps, in seconds.
fn now() -> f64 {
    // SAFETY: reads the host clock.
    unsafe { CMClock::host_time_clock().time().seconds() }
}

fn seconds(time: CMTime) -> f64 {
    // SAFETY: plain arithmetic on a value.
    unsafe { time.seconds() }
}

impl Feed {
    fn closed(&self) -> MutexGuard<'_, bool> {
        self.closed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn next(&self) -> MutexGuard<'_, Next> {
        self.next.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a picture from the capture's queue, which must not be held up when the stream is
    /// slower than the display: the next picture may be the one to send.
    fn captured(&self, image: CFRetained<CVImageBuffer>, stamp: CMTime) {
        let mut next = self.next();
        if let Some(slots) = &mut next.slots {
            slots.came(seconds(stamp), now());
            next.picture = Some(SendBox((image, stamp)));
            self.changed.notify_one();
            return;
        }
        drop(next);
        let closed = self.closed();
        if *closed {
            return;
        }
        // One left from before the stream took every refresh is older than this.
        self.next().picture = None;
        self.encoder.encode(&image, stamp);
    }

    /// Encodes each waiting picture when its turn comes, until the capture ends.
    fn encode_in_turn(&self) {
        super::raise_thread_qos();
        while self.wait_for_turn() {
            let closed = self.closed();
            // Taken only now: a newer one may have come while the last was being encoded.
            let picture = {
                let mut next = self.next();
                let picture = next.picture.take();
                if let (Some(slots), Some(SendBox((_, stamp)))) = (&mut next.slots, &picture) {
                    slots.sent(seconds(*stamp));
                }
                picture
            };
            if let Some(SendBox((image, stamp))) = picture
                && !*closed
            {
                self.encoder.encode(&image, stamp);
            }
        }
    }

    /// Waits until a picture may go; false once the capture ends.
    fn wait_for_turn(&self) -> bool {
        let mut next = self.next();
        loop {
            if next.ended {
                return false;
            }
            let wait = next.picture.as_ref().map(|SendBox((_, stamp))| {
                next.slots
                    .as_ref()
                    .map_or(Duration::ZERO, |slots| slots.wait(seconds(*stamp), now()))
            });
            next = match wait {
                Some(Duration::ZERO) => return true,
                Some(wait) => {
                    self.changed
                        .wait_timeout(next, wait)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self
                    .changed
                    .wait(next)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
    }
}

/// A [`Feed`] and its thread. Once dropped, no picture reaches the encoder.
struct Feeding {
    feed: Arc<Feed>,
    thread: Option<JoinHandle<()>>,
}

impl Feeding {
    fn start(encoder: Arc<Encoder>, slots: Option<Slots>) -> Result<Self, String> {
        let feed = Arc::new(Feed {
            encoder,
            closed: Mutex::new(false),
            next: Mutex::new(Next {
                slots,
                picture: None,
                ended: false,
            }),
            changed: Condvar::new(),
        });
        let thread = std::thread::Builder::new()
            .name("deskstream-encode".into())
            .spawn({
                let feed = Arc::clone(&feed);
                move || feed.encode_in_turn()
            })
            .map_err(|error| format!("could not start the encoding thread: {error}"))?;
        Ok(Self {
            feed,
            thread: Some(thread),
        })
    }
}

impl Drop for Feeding {
    fn drop(&mut self) {
        *self.feed.closed() = true;
        self.feed.next().ended = true;
        self.feed.changed.notify_one();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            warn!("the encoding thread panicked");
        }
    }
}

pub struct OutputIvars {
    display: CGDirectDisplayID,
    feed: Arc<Feed>,
    sink: FrameSink,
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
            // SAFETY: a complete screen sample carries its pixel buffer.
            let Some(image) = (unsafe { sample.image_buffer() }) else {
                return;
            };
            // SAFETY: the sample is valid for this callback.
            let presentation = unsafe { sample.presentation_time_stamp() };
            self.ivars().feed.captured(image, presentation);
        }
    }

    unsafe impl SCStreamDelegate for CaptureOutput {
        /// Someone stopped sharing from the menu bar, the display went away, or capture failed.
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
            let ivars = self.ivars();
            let closed = ivars.feed.closed();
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
    fn new(display: CGDirectDisplayID, feed: Arc<Feed>, sink: FrameSink) -> Retained<Self> {
        let this = Self::alloc().set_ivars(OutputIvars {
            display,
            feed,
            sink,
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
    feeding: Feeding,
    /// How often the display refreshes, 0 when it does not say.
    refresh_hz: f64,
    _output: Retained<CaptureOutput>,
    _queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: SCStream may be stopped from any thread; the guard only does that and releases it.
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
        // Every refresh, whatever the stream's rate: a minimum of one frame drops those that come a
        // hair early and hands over the rest later. The default is 1/60 s.
        config.setMinimumFrameInterval(CMTime::new(0, 1));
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
        refresh_hz,
        pixel_format,
        shows_cursor,
    } = format;
    let feeding = Feeding::start(Arc::clone(&encoder), Slots::new(fps, refresh_hz))?;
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
        let output = CaptureOutput::new(display, Arc::clone(&feeding.feed), sink);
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
            feeding,
            refresh_hz,
            _output: output,
            _queue: queue,
        })
    }
}

impl Capture {
    /// Goes on at `fps`.
    pub fn change_rate(&self, fps: u32) {
        let feed = &self.feeding.feed;
        feed.next().slots = Slots::new(fps, self.refresh_hz);
        // A waiting picture may have less time to wait now.
        feed.changed.notify_one();
        info!(fps, "the capture's rate changed");
    }
}

impl Drop for Capture {
    /// Once this returns no frame reaches the encoder, whether or not the stream stopped.
    fn drop(&mut self) {
        // Released before stopping, which may wait on a callback that wants it.
        *self.feeding.feed.closed() = true;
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
