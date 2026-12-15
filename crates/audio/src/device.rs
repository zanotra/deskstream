//! A stream kept open on a sound device that may come and go. A thread of its own opens it, opens
//! it again when the stream reports that it failed, and retries every second while it cannot.
//! The stream lives and dies on that thread, since some platforms' streams must.

use std::fmt::Display;
use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::Duration;

use tracing::{debug, warn};

/// How long to wait before trying a device that failed to open again.
const RETRY: Duration = Duration::from_secs(1);

#[derive(Debug)]
enum Event {
    /// The stream opened as this generation failed and must be opened again.
    Failed(u64, String),
    Quit,
}

/// Tells the keeper that the stream it was handed to has failed. For a device's error callback.
#[derive(Clone, Debug)]
pub struct Failed {
    generation: u64,
    events: mpsc::Sender<Event>,
}

impl Failed {
    pub fn report(&self, reason: impl Display) {
        // Fails only once the keeper quit.
        let _ = self
            .events
            .send(Event::Failed(self.generation, reason.to_string()));
    }
}

#[cfg(feature = "cpal")]
impl Failed {
    /// Reports an error from a cpal stream of `what` when it ends the stream; the stream plays on
    /// through the rest.
    pub fn cpal(&self, what: &str, error: &cpal::Error) {
        use cpal::ErrorKind;
        match error.kind() {
            ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied | ErrorKind::Xrun => {
                debug!("{what}: {error}");
            }
            _ => self.report(error),
        }
    }
}

/// Keeps a stream open until dropped.
pub struct KeepOpen {
    events: mpsc::Sender<Event>,
    thread: Option<JoinHandle<()>>,
}

impl KeepOpen {
    /// Starts the thread `thread`, which calls `open` until it gives a stream, and again each
    /// time that stream reports through the [`Failed`] it was given. `opened` hears whether a
    /// stream is open. `what` names the sound in the log.
    pub fn start<S, E: Display>(
        thread: &str,
        what: &'static str,
        mut open: impl FnMut(Failed) -> Result<S, E> + Send + 'static,
        opened: impl Fn(bool) + Send + 'static,
    ) -> io::Result<Self> {
        let (events, received) = mpsc::channel();
        let failures = events.clone();
        let thread = std::thread::Builder::new()
            .name(thread.into())
            .spawn(move || {
                let mut failing = false;
                for generation in 0u64.. {
                    let failed = Failed {
                        generation,
                        events: failures.clone(),
                    };
                    let stream = match open(failed) {
                        Ok(stream) => Some(stream),
                        // Said once, not every retry.
                        Err(error) if failing => {
                            debug!("still no {what}: {error:#}");
                            None
                        }
                        Err(error) => {
                            warn!("no {what} until a device opens: {error:#}");
                            None
                        }
                    };
                    failing = stream.is_none();
                    opened(stream.is_some());
                    let again = loop {
                        let event = if stream.is_some() {
                            received.recv().map_err(|_| RecvTimeoutError::Disconnected)
                        } else {
                            received.recv_timeout(RETRY)
                        };
                        match event {
                            // A stream that failed before it was replaced may still report.
                            Ok(Event::Failed(from, _)) if from != generation => {}
                            Ok(Event::Failed(_, reason)) => {
                                warn!("{what} stopped ({reason}); opening the device again");
                                break true;
                            }
                            Err(RecvTimeoutError::Timeout) => break true,
                            Ok(Event::Quit) | Err(RecvTimeoutError::Disconnected) => break false,
                        }
                    };
                    opened(false);
                    drop(stream);
                    if !again {
                        return;
                    }
                }
            })?;
        Ok(Self {
            events,
            thread: Some(thread),
        })
    }
}

impl Drop for KeepOpen {
    fn drop(&mut self) {
        // Fails only when the thread already ended.
        let _ = self.events.send(Event::Quit);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            warn!("a sound device thread panicked");
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use super::*;

    /// What the keeper did, in order.
    type Log = Arc<Mutex<Vec<String>>>;

    struct Stream(u64, Log);

    impl Drop for Stream {
        fn drop(&mut self) {
            self.1.lock().unwrap().push(format!("closed {}", self.0));
        }
    }

    fn wait_for(log: &Log, entries: usize) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while log.lock().unwrap().len() < entries {
            assert!(Instant::now() < deadline, "{:?}", log.lock().unwrap());
            std::thread::sleep(Duration::from_millis(5));
        }
        log.lock().unwrap().clone()
    }

    #[test]
    fn a_failed_stream_is_opened_again_and_a_stale_failure_ignored() {
        let log = Log::default();
        let failures = Arc::new(Mutex::new(Vec::new()));
        let keeper = {
            let (log, failures) = (Arc::clone(&log), Arc::clone(&failures));
            let mut tries = 0;
            KeepOpen::start(
                "test-device",
                "test sound",
                move |failed: Failed| {
                    tries += 1;
                    if tries == 2 {
                        log.lock().unwrap().push("could not open".into());
                        return Err("no device");
                    }
                    // The handle first: the test reads it once it sees the entry.
                    failures.lock().unwrap().push(failed);
                    log.lock().unwrap().push(format!("opened {tries}"));
                    Ok(Stream(tries, Arc::clone(&log)))
                },
                |_| {},
            )
            .unwrap()
        };
        wait_for(&log, 1);
        let first = failures.lock().unwrap()[0].clone();
        first.report("unplugged");
        // The second try fails and the third comes a second later.
        wait_for(&log, 4);
        // The first stream's failure again, after it was replaced: nothing happens.
        first.report("unplugged");
        std::thread::sleep(Duration::from_millis(50));
        drop(keeper);
        assert_eq!(
            *log.lock().unwrap(),
            [
                "opened 1",
                "closed 1",
                "could not open",
                "opened 3",
                "closed 3"
            ]
        );
    }
}
