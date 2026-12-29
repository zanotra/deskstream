use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use deskstream_net::client::{ClientSession, InputSender, SharingControl};
use deskstream_proto::control::Os;
use deskstream_proto::share::Sharing;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::{Action, Command, Controller, Event, Shared};
use crate::data::Data;
use crate::geometry::Rect;
use crate::session::Screen;
use crate::settings::{Mode, SessionSettings};
use crate::sound::Sound;
use crate::stats::Summary;
use crate::{Ended, View};

/// A callback holds its own reference while native window operations can re-enter it.
pub(crate) struct Window {
    controller: RefCell<Controller>,
    pub shared: Arc<Shared>,
    pub input: InputSender,
    pub sharing: SharingControl,
    pub data: Data,
}

#[must_use]
pub(crate) struct Operations {
    #[cfg(windows)]
    pub capture: Option<bool>,
    #[cfg(target_os = "macos")]
    pub cursor_dirty: bool,
    pub command: Option<Command>,
}

impl Window {
    pub fn new(
        shared: Arc<Shared>,
        settings: &SessionSettings,
        input: InputSender,
        session: &ClientSession,
        sound: Option<Sound>,
        data: Data,
    ) -> Rc<Self> {
        let client = if cfg!(windows) {
            Os::Windows
        } else {
            Os::MacOs
        };
        let swap = crate::keymap::swaps(settings.swap_command_control, client, session.host_os);
        Rc::new(Self {
            controller: RefCell::new(Controller::new(Arc::clone(&shared), swap, sound)),
            shared,
            input,
            sharing: session.sharing.clone(),
            data,
        })
    }

    #[cfg(windows)]
    pub fn sound(&self) -> Option<Sound> {
        self.controller.borrow().sound.clone()
    }

    pub fn video_rect(&self) -> Rect {
        self.controller.borrow().video_rect()
    }

    pub fn video(&self, mode: Mode) {
        match self.shared.ask_video(mode) {
            Some(choice) => self.input.video(choice.formats, choice.fit),
            None => debug!("this window has no choice of video"),
        }
    }

    /// Follows the window to `screen`, or to its new mode, with a stream that fits it there.
    pub fn follow(&self, screen: Screen) {
        match self.shared.follow(screen) {
            Ok(Some(choice)) => {
                info!(
                    width = choice.fit.max_width,
                    height = choice.fit.max_height,
                    fps = choice.fit.max_fps,
                    "asking for a stream that fits the window's monitor"
                );
                self.input.video(choice.formats, choice.fit);
            }
            Ok(None) => {}
            Err(error) => warn!("a window keeps its stream: {error:#}"),
        }
    }

    pub fn dispatch(&self, event: Event) -> Operations {
        let effects = self.controller.borrow_mut().handle(event);
        if let Some(input) = effects.input {
            match effects.through {
                Some(slot) => self.input.for_slot(slot).send(input),
                None => self.input.send(input),
            }
        }
        let mut command = None;
        match effects.action {
            Some(Action::Window(action)) => command = Some(action),
            Some(Action::SaveMenuButton(at)) => {
                if let Err(error) = self.data.set_menu_button_at(at) {
                    warn!("could not keep the menu button's place: {error:#}");
                }
            }
            Some(Action::SetSound(on)) => self.input.set_sound(on),
            Some(Action::ToggleClipboard) => {
                let clipboard = !self.sharing.status().mine.clipboard;
                self.sharing.set(Sharing { clipboard });
            }
            Some(Action::SendFiles) => {
                let sharing = self.sharing.clone();
                // Reading the clipboard can wait for another application.
                std::thread::spawn(move || {
                    sharing.send_files(deskstream_clipboard::copied_files())
                });
            }
            Some(Action::CancelFiles) => self.sharing.cancel_files(),
            None => {}
        }
        Operations {
            #[cfg(windows)]
            capture: effects.capture,
            #[cfg(target_os = "macos")]
            cursor_dirty: effects.cursor_dirty,
            command,
        }
    }
}

/// The first failure explains the session's end, even when closing the window
/// also shuts down the connection and renderer.
#[derive(Clone, Default)]
pub(crate) struct Ending {
    reason: Arc<Mutex<Option<String>>>,
    timed_out: Arc<AtomicBool>,
}

impl Ending {
    fn reason(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.reason.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn on_failure(
        &self,
        close: impl Fn() + Send + Clone + 'static,
    ) -> impl Fn(String) + Send + Clone + 'static {
        let ending = self.clone();
        move |why| {
            ending.reason().get_or_insert(why);
            close();
        }
    }

    pub fn watch(
        &self,
        runtime: &Runtime,
        view: &View,
        close: impl Fn() + Send + Clone + 'static,
    ) -> Result<Vec<JoinHandle<()>>> {
        if view.end_with_stdin {
            crate::stop::on_stdin_closed(close.clone())
                .context("could not listen for the launcher's Disconnect")?;
        }
        let mut tasks = vec![crate::stop::on_request(
            runtime.handle(),
            self.on_failure(close.clone()),
        )];
        if let Some(after) = view.close_after {
            let timed_out = Arc::clone(&self.timed_out);
            tasks.push(runtime.spawn(async move {
                tokio::time::sleep(after).await;
                timed_out.store(true, Ordering::Release);
                close();
            }));
        }
        Ok(tasks)
    }

    pub fn run(
        &self,
        runtime: &Runtime,
        session: &ClientSession,
        shared: &Shared,
        end: impl FnOnce(String) + Send,
        run_loop: impl FnOnce(),
    ) {
        let user_quit = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let error = runtime.block_on(session.closed());
                if !user_quit.load(Ordering::Acquire) {
                    end(error.to_string());
                }
            });
            run_loop();
            if self.reason().is_none() {
                user_quit.store(true, Ordering::Release);
            }
            session.close();
            shared.quit();
        });
    }

    pub fn finish(
        &self,
        session: &ClientSession,
        sound: Option<&Sound>,
        renderer: std::thread::Result<Summary>,
    ) -> Ended {
        // A panicked render thread has no timings to report.
        let summary = renderer.ok().map(|mut summary| {
            summary.sound = sound.and_then(Sound::summary);
            summary.startup.first_sound_ms = sound
                .and_then(Sound::first_heard)
                .and_then(|heard| summary.startup.at(heard));
            summary
        });
        Ended {
            reason: self.reason().take(),
            summary,
            timed_out: self.timed_out.load(Ordering::Acquire),
            stream: *session.stream.borrow(),
        }
    }
}
