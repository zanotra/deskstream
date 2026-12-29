//! Making the displays a client asks for as its session starts: one at a time and in its order,
//! since each goes right of those there already.

use std::collections::VecDeque;
use std::sync::Arc;

use deskstream_proto::control::{DisplayId, Target, VirtualMode};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::host::PlatformSession;

pub(crate) struct Making {
    left: VecDeque<VirtualMode>,
    /// The one being made now.
    current: Option<JoinHandle<Option<DisplayId>>>,
}

impl Making {
    pub fn new(make: Vec<VirtualMode>) -> Self {
        Self {
            left: make.into(),
            current: None,
        }
    }

    pub fn is_done(&self) -> bool {
        self.left.is_empty() && self.current.is_none()
    }

    pub fn is_making(&self) -> bool {
        self.current.is_some()
    }

    /// Makes the next display, or None when it could not be made; never returns once all are.
    /// Cancel-safe: the display being made is waited for by the next call, or by
    /// [`Making::end`].
    pub async fn next(&mut self, platform: &Arc<dyn PlatformSession>) -> Option<DisplayId> {
        if self.current.is_none() {
            let Some(mode) = self.left.pop_front() else {
                return std::future::pending().await;
            };
            let platform = Arc::clone(platform);
            let later: Vec<_> = self.left.iter().copied().collect();
            self.current = Some(tokio::task::spawn_blocking(move || {
                match platform.make(mode, &later) {
                    Ok(id) => {
                        info!(display = id.0, %mode, "a display for the session is ready");
                        Some(id)
                    }
                    Err(reason) => {
                        warn!(%mode, %reason, "could not make a display for the session");
                        None
                    }
                }
            }));
        }
        let made = match &mut self.current {
            Some(current) => current.await,
            None => return None,
        };
        self.current = None;
        made.unwrap_or_else(|error| {
            warn!(%error, "making a display for the session crashed");
            None
        })
    }

    /// Makes what stream 0 needs to open on `show`: the display of that shape and those before
    /// it, so they keep their order, or with no `show` the first that can be made. Makes every
    /// one for a client that does not `hear_later` of the rest.
    pub async fn first(
        &mut self,
        platform: &Arc<dyn PlatformSession>,
        show: Option<Target>,
        hears_later: bool,
    ) -> Vec<Option<DisplayId>> {
        let shaped = match show {
            Some(Target::Virtual(mode)) => self.left.iter().position(|&left| left == mode),
            _ => None,
        };
        let mut made: Vec<Option<DisplayId>> = Vec::new();
        while !self.is_done() {
            let enough = match show {
                None => made.iter().any(Option::is_some),
                Some(_) => shaped.is_none_or(|at| made.len() > at),
            };
            if enough && hears_later {
                break;
            }
            made.push(self.next(platform).await);
        }
        made
    }

    /// Makes no more, and waits for the display being made, which then goes with the session.
    pub async fn end(self) {
        if let Some(current) = self.current
            && let Err(error) = current.await
        {
            warn!(%error, "making a display for the session crashed");
        }
    }
}
