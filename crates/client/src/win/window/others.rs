//! The session's windows other than its first: opening one for a stream the host opens, and
//! closing it, with what other threads tell the window thread about them.

use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use deskstream_net::Frames;
use deskstream_net::client::ClientStream;
use deskstream_proto::control::{DisplayId, MAX_STREAMS, Slot, Target};
use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, GetClientRect, GetWindowRect, SW_SHOW, ShowWindow,
};

use super::{
    App, CASCADE, Common, HostPointer, Own, State, WM_EVENTS, WM_POINTER_CHANGED, create,
    enter_fullscreen, handle, new_shared, post, scale, title, with_app, with_state,
};
use crate::displays;
use crate::geometry::Rect;
use crate::render::{self, Feed, Shared};
use crate::session::{Screen, Videos};
use crate::settings::Mode;
use crate::stats::Summary;
use crate::win::d3d::Device;
use crate::win::monitor::{self, Monitor};
use crate::win::render::{WinPipeline, WindowHandle};
use crate::window::{Event as WindowEvent, Window};

/// Where a new window goes.
#[derive(Clone, Copy)]
pub(super) enum Place {
    /// Beside the window that asked for it, on that window's monitor.
    Beside(WindowHandle),
    /// Filling the monitor with this work area and mode.
    Fill { area: Rect, screen: Screen },
}

impl Place {
    pub(super) fn filling(monitor: &Monitor) -> Self {
        Self::Fill {
            area: monitor.work_area,
            screen: monitor.screen,
        }
    }
}

/// What other threads tell the window thread, through the session's window.
pub(super) enum Event {
    /// The host answered a window's ask for stream `slot`.
    Opened {
        slot: Slot,
        display: DisplayId,
        asked: WindowHandle,
        place: Place,
        /// What each video mode asks for on the window's monitor, and the mode whose fit the
        /// stream was opened at.
        videos: Videos,
        mode: Mode,
        opened: std::result::Result<(ClientStream, Frames), String>,
    },
    /// `window`'s stream ended: the host closed it, or it could not be shown.
    Closed {
        window: WindowHandle,
        reason: String,
    },
    /// The host did not remove a display.
    RemoveRefused(DisplayId, String),
    /// The host made another of the displays asked for at connect, or could not.
    DisplayMade,
}

/// Queues `event` for the session's window, from any thread.
pub(super) fn tell_main(events: &Mutex<Vec<Event>>, main: WindowHandle, event: Event) {
    events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(event);
    post(main, WM_EVENTS);
}

/// Opens the windows due at connect, of the displays the host has made and lists by now, and says
/// so once it made fewer than asked for.
pub(super) fn open_at_connect() {
    let due = with_app(|app| {
        let session = &app.common.session;
        let made = session.made.borrow().clone();
        let due = app
            .at_connect
            .next(&made, &session.displays.borrow(), &app.shown.shown());
        let main = app.common.main;
        if due.last
            && let Some(notice) = displays::made_notice(session.makes_displays, &made)
        {
            app.tell(main, notice);
        }
        (main, due.windows)
    });
    let Some((main, windows)) = due else {
        return;
    };
    for (display, monitor) in windows {
        let beside = Place::Beside(handle(main));
        let place = monitor.map_or(beside, |monitor| Place::filling(&monitor));
        open_window(main, Some(display), place);
    }
}

/// Asks the host for stream of `display`, or with None its next display no window shows, for a
/// new window at `place`. Window `asked` hears why when it cannot.
pub(super) fn open_window(asked: HWND, display: Option<DisplayId>, place: Place) {
    // Read outside the state: it asks Windows, which may send messages.
    let screen = match place {
        Place::Fill { screen, .. } => Ok(screen),
        Place::Beside(beside) => {
            monitor::of_window(HWND(beside.0 as *mut _)).map(|monitor| monitor.screen)
        }
    };
    with_app(|app| {
        let screen = match screen {
            Ok(screen) => screen,
            Err(error) => {
                warn!("{error:#}");
                return app.tell(asked, "This PC's monitors could not be read".to_owned());
            }
        };
        let host = app.common.session.host_name.clone();
        let listed = app.common.session.displays.borrow().clone();
        let shown = app.shown.shown();
        let id = match display {
            Some(id) if shown.contains(&id) => {
                return app.tell(asked, format!("{} already has a window", app.name(id)));
            }
            Some(id) => id,
            None => match listed
                .iter()
                .map(|listed| listed.id)
                .find(|id| !shown.contains(id))
            {
                Some(id) => id,
                None => return app.tell(asked, format!("Each display of {host} has a window")),
            },
        };
        let Some(slot) = app.shown.reserve(id) else {
            return app.tell(
                asked,
                format!("A session shows at most {MAX_STREAMS} displays at once"),
            );
        };
        let videos = app.videos.on(screen);
        let mode = videos.asked();
        let fit = match videos.choice(mode) {
            Ok(choice) => choice.fit,
            Err(error) => {
                app.shown.release(slot);
                return app.tell(asked, format!("{error:#}"));
            }
        };
        app.menus_changed();
        info!(slot, display = id.0, "opening a display in a new window");
        let (session, events, main) = (
            Arc::clone(&app.common.session),
            Arc::clone(&app.common.events),
            handle(app.common.main),
        );
        let asked = handle(asked);
        app.common.runtime.spawn(async move {
            let opened = session.open(slot, Some(Target::Display(id)), fit).await;
            let event = Event::Opened {
                slot,
                display: id,
                asked,
                place,
                videos,
                mode,
                opened,
            };
            tell_main(&events, main, event);
        });
    });
}

/// Handles what other threads queued for the window thread.
pub(super) fn handle_events() {
    let events = with_app(|app| {
        std::mem::take(
            &mut *app
                .common
                .events
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    })
    .unwrap_or_default();
    for event in events {
        match event {
            Event::Opened {
                slot,
                display: id,
                asked,
                place,
                videos,
                mode,
                opened,
            } => {
                let asked = HWND(asked.0 as *mut _);
                let added = opened.and_then(|(stream, frames)| {
                    add_window(stream, frames, place, videos, mode)
                        .map_err(|error| format!("{error:#}"))
                });
                if let Err(reason) = added {
                    warn!(slot, display = id.0, %reason, "could not open a window");
                    with_app(|app| {
                        app.shown.release(slot);
                        app.menus_changed();
                        let name = app.name(id);
                        let host = app.common.session.host_name.clone();
                        app.tell(asked, format!("{host} could not open {name}: {reason}"));
                    });
                }
            }
            Event::Closed { window, reason } => {
                let window = HWND(window.0 as *mut _);
                let shown = with_state(window, |state| state.stream.borrow().display);
                if let Some(display) = shown {
                    info!(%reason, "a window's stream ended");
                    with_app(|app| {
                        let name = app.name(display);
                        let main = app.common.main;
                        app.tell(main, format!("The window of {name} closed: {reason}"));
                    });
                    close_window(window);
                }
            }
            Event::DisplayMade => open_at_connect(),
            Event::RemoveRefused(display, reason) => {
                with_app(|app| {
                    let asked = app.removing.take().unwrap_or(app.common.main);
                    let name = app.name(display);
                    let host = app.common.session.host_name.clone();
                    app.tell(asked, format!("{host} did not remove {name}: {reason}"));
                });
            }
        }
    }
}

/// Makes a window for `stream`, which the host opened in the hello's formats at the fit of
/// `mode`, with `videos` for its monitor.
fn add_window(
    stream: ClientStream,
    frames: Frames,
    place: Place,
    videos: Videos,
    mode: Mode,
) -> Result<()> {
    let Some(common) = with_app(|app| Rc::clone(&app.common)) else {
        anyhow::bail!("the session is ending");
    };
    // Read before the new window exists, which makes it the one in front.
    let placed = match place {
        Place::Fill { area, .. } => area.centered(1280, 720),
        Place::Beside(beside) => {
            let mut rect = RECT::default();
            // SAFETY: a window handle, perhaps of a window gone, and an out pointer.
            unsafe { GetWindowRect(HWND(beside.0 as *mut _), &mut rect) }
                .context("could not find the window that asked")?;
            Rect {
                left: rect.left + CASCADE,
                top: rect.top + CASCADE,
                width: 1280,
                height: 720,
            }
        }
    };
    // A mode chosen in a menu, before the window was asked for or since, asks for its own.
    let asked = videos.asked();
    if (asked != common.settings.mode || asked != mode)
        && let Some(choice) = videos.ask(asked)
    {
        stream.input.video(choice.formats, choice.fit);
    }
    let device = Device::new().context("could not make a GPU device for the window")?;
    let feed = Feed::secondary(Arc::clone(&common.render), &stream, frames);
    let shared = Arc::new(new_shared(&common.settings, &feed, videos));
    let hwnd = create(&title(&common.session.host_name), placed)?;
    let windowed = matches!(place, Place::Fill { .. })
        .then(|| enter_fullscreen(hwnd))
        .flatten();
    shared.set_fullscreen(windowed.is_some());
    let (renderer, closed) = match start_window(hwnd, &stream, feed, &shared, device, &common) {
        Ok(started) => started,
        Err(error) => {
            // SAFETY: our own window, never shown.
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(error);
        }
    };
    let mut state = State {
        hwnd,
        controls: Window::new(
            shared,
            &common.settings,
            stream.input.clone(),
            &common.session,
            common.render.audio.sound.clone(),
            common.data.clone(),
        ),
        windowed,
        host_pointer: common.session.cursor.clone(),
        shown_pointer: HostPointer::Hidden,
        pointer_scale: 0.0,
        stream: stream.info.clone(),
        leave_tracked: false,
        // Last, since it takes the stream the fields above read.
        own: Some(Own {
            stream,
            renderer,
            closed,
        }),
    };
    // The window was sized before it had a state, so its pointer was never made.
    state.update_pointer();
    with_app(|app| {
        app.shown.opened(state.slot(), state.stream.clone());
        app.windows.push(state);
        app.menus_changed();
    });
    // SAFETY: plain call on our own window.
    let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
    Ok(())
}

/// Starts drawing `stream` in window `hwnd`, and closing the window when the host closes the
/// stream.
fn start_window(
    hwnd: HWND,
    stream: &ClientStream,
    feed: Feed,
    shared: &Arc<Shared>,
    device: Device,
    common: &Common,
) -> Result<(
    std::thread::JoinHandle<Summary>,
    tokio::task::JoinHandle<()>,
)> {
    let mut client = RECT::default();
    // SAFETY: valid window and out pointer.
    unsafe { GetClientRect(hwnd, &mut client) }.context("could not size the window")?;
    shared.set_window((client.right as u32, client.bottom as u32), scale(hwnd));
    let (window, main) = (handle(hwnd), handle(common.main));
    let failed = {
        let events = Arc::clone(&common.events);
        move |reason: String| tell_main(&events, main, Event::Closed { window, reason })
    };
    let renderer = render::spawn(
        {
            let vsync = common.settings.vsync;
            move |codec| WinPipeline::new(device, window, codec, vsync)
        },
        common.runtime.clone(),
        feed,
        Arc::clone(shared),
        move || post(window, WM_POINTER_CHANGED),
        failed,
    )
    .context("could not start the window's render thread")?;
    let closed = {
        let (mut closed, events) = (stream.closed.clone(), Arc::clone(&common.events));
        common.runtime.spawn(async move {
            let Ok(reason) = closed.wait_for(Option::is_some).await else {
                return;
            };
            let reason = reason.clone().unwrap_or_default();
            tell_main(&events, main, Event::Closed { window, reason });
        })
    };
    Ok((renderer, closed))
}

/// Closes window `hwnd`. The session's window ends the session, closing every other first.
pub(super) fn close_window(hwnd: HWND) {
    let main = with_app(|app| app.common.main);
    if main == Some(hwnd) {
        let others: Vec<HWND> = with_app(|app| {
            app.windows
                .iter()
                .map(|state| state.hwnd)
                .filter(|&other| other != hwnd)
                .collect()
        })
        .unwrap_or_default();
        for other in others {
            close_window(other);
        }
    } else {
        let Some(Some(state)) = with_app(|app| app.take(hwnd)) else {
            return;
        };
        drop(state);
    }
    // SAFETY: destroying our own window.
    let _ = unsafe { DestroyWindow(hwnd) };
}

impl App {
    /// Shows `text` in window `hwnd`, or in the session's when that one is gone.
    pub(super) fn tell(&self, hwnd: HWND, text: String) {
        let at = self
            .windows
            .iter()
            .position(|state| state.hwnd == hwnd)
            .unwrap_or(0);
        if let Some(state) = self.windows.get(at) {
            state.controls.shared.tell(text);
        }
    }

    /// `display`'s name for a notice.
    pub(super) fn name(&self, display: DisplayId) -> String {
        displays::label(&self.common.session.displays.borrow(), display)
            .unwrap_or_else(|| format!("display {}", display.0))
    }

    /// Takes window `hwnd` out, releasing what its host stream holds and its slot. Dropping what
    /// it returns closes the stream.
    fn take(&mut self, hwnd: HWND) -> Option<State> {
        let at = self.windows.iter().position(|state| state.hwnd == hwnd)?;
        let mut state = self.windows.remove(at);
        // Destruction takes care of capture and the cursor.
        let _ = state.controls.dispatch(WindowEvent::LostFocus);
        state.controls.shared.quit();
        if let Some(own) = state.own.take() {
            self.shown.release(own.stream.slot);
            self.menus_changed();
            own.closed.abort();
            // Its frames end with the stream, which ends the render thread.
            drop(own.stream);
            self.closed.retain(|renderer| !renderer.is_finished());
            self.closed.push(own.renderer);
        }
        Some(state)
    }

    /// The windows' displays changed: an open menu offers others now.
    fn menus_changed(&self) {
        for state in &self.windows {
            state.controls.shared.wake.notify_one();
        }
    }
}
