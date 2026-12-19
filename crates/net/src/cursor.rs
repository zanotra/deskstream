//! The host's pointer image on its way to the client. Only the latest shape matters, so a
//! change overwrites one the session has not sent yet.

use deskstream_proto::control::CursorImage;
use tokio::sync::watch;

/// Where the host platform reports the pointer's shape. Cheap to clone and callable from any
/// thread. Nothing is sent until the first report.
#[derive(Clone, Debug)]
pub struct CursorSink {
    tx: watch::Sender<Option<CursorImage>>,
}

impl CursorSink {
    pub(crate) fn new() -> (Self, watch::Receiver<Option<CursorImage>>) {
        let (tx, rx) = watch::channel(None);
        (Self { tx }, rx)
    }

    /// Reports the pointer's shape, or None while it is hidden. A shape equal to the last one
    /// sends nothing.
    pub fn update(&self, image: Option<CursorImage>) {
        self.tx.send_if_modified(|current| {
            if *current == image {
                return false;
            }
            *current = image;
            true
        });
    }
}
