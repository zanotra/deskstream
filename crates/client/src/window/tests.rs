use deskstream_net::SessionClock;
use deskstream_net::identity::Fingerprint;
use deskstream_proto::keys::{ALT_LEFT, CONTROL_LEFT, META_LEFT, SHIFT_LEFT};
use tokio::sync::mpsc;

use super::*;
use crate::View;
use crate::decoding::Decoding;
use crate::session::{Screen, Videos};
use crate::settings::{Settings, SoundDelay};
use crate::sound::Speaker;
use crate::stats::SoundState;

const M: u16 = 0x10;
const SPACE: u16 = 0x2c;
const ESC: u16 = 0x29;
const A: u16 = 0x04;

fn controller(sound: Option<Sound>) -> Controller {
    let view = View {
        settings: Settings::default().for_device(Fingerprint([1; 32])),
        close_after: None,
        end_with_stdin: false,
        max_frame_bytes: None,
        show: None,
    };
    let screen = Screen {
        width: 1600,
        height: 1200,
        refresh: 60,
    };
    let decoding = Decoding {
        gpu: "test".into(),
        screen: (1600, 1200),
        formats: vec![],
    };
    let shared = Arc::new(Shared::new(
        (1600, 800),
        Menu::new(None, true, true),
        Videos::new(decoding, &view, screen),
        |_| menu::Status {
            toggles: vec![(menu::Toggle::Fullscreen, false)],
            ..Default::default()
        },
    ));
    shared.set_window((1600, 1200), 2.0);
    Controller::new(shared, true, sound)
}

fn key(usage: u16, down: bool) -> Event {
    Event::Key { usage, down }
}

fn chord(controller: &mut Controller) {
    for (usage, host) in [
        (CONTROL_LEFT, META_LEFT),
        (SHIFT_LEFT, SHIFT_LEFT),
        (ALT_LEFT, ALT_LEFT),
    ] {
        assert_eq!(
            controller.handle(key(usage, true)).input,
            Some(InputEvent::Key {
                usage: host,
                down: true
            })
        );
    }
}

fn at(x: i32, y: i32) -> Position {
    Position {
        point: Point {
            x: x as f32,
            y: y as f32,
        },
        pixel: (2 * x, 2 * y),
        elsewhere: None,
    }
}

/// A place off this window's right edge, at `x` and 7 on stream 2's.
fn over_another(x: u16) -> Position {
    Position {
        elsewhere: Some(Spot { slot: 2, x, y: 7 }),
        ..at(900, 100)
    }
}

fn button(button: MouseButton, down: bool, at: Position) -> Event {
    Event::Button { button, down, at }
}

fn menu_button(down: bool) -> Event {
    button(MouseButton::Left, down, at(400, 22))
}

#[tokio::test]
async fn physical_mute_chord_updates_sound_and_wakes_the_overlay_once_per_press() {
    let (_tx, packets) = mpsc::channel(1);
    let speaker = Speaker::start(
        &tokio::runtime::Handle::current(),
        packets,
        Arc::new(SessionClock::new()),
        SoundDelay::Lowest,
        |_, _| Ok(()),
    )
    .unwrap();
    let sound = speaker.sound();
    let mut c = controller(Some(sound.clone()));
    chord(&mut c);
    // Consume the wake from sizing the window.
    c.shared.wake.notified().await;
    for on in [false, true] {
        let effects = c.handle(key(M, true));
        assert_eq!(effects.input, None);
        assert_eq!(effects.action, Some(Action::SetSound(on)));
        assert_eq!(sound.state() == SoundState::Muted, !on);
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            c.shared.wake.notified(),
        )
        .await
        .expect("mute must wake a renderer waiting on a still picture");
        assert_eq!(c.handle(key(M, true)), Effects::default());
        assert_eq!(c.handle(key(M, false)), Effects::default());
    }
}

#[test]
fn a_host_key_repeating_under_the_chord_keeps_its_release() {
    let mut c = controller(None);
    let enter = 0x28;
    assert_eq!(
        c.handle(key(enter, true)).input,
        Some(InputEvent::Key {
            usage: enter,
            down: true
        })
    );
    chord(&mut c);
    for down in [true, false] {
        assert_eq!(
            c.handle(key(enter, down)).input,
            Some(InputEvent::Key { usage: enter, down })
        );
    }
    assert_eq!(
        c.handle(key(enter, true)).action,
        Some(Action::Window(Command::ToggleFullscreen))
    );
    assert_eq!(
        c.handle(key(CONTROL_LEFT, false)).input,
        Some(InputEvent::Key {
            usage: META_LEFT,
            down: false
        })
    );
    assert_eq!(c.handle(key(enter, false)), Effects::default());
}

#[test]
fn the_same_physical_chord_opens_and_closes_without_leaking_held_keys() {
    let mut c = controller(None);
    chord(&mut c);
    let open = c.handle(key(SPACE, true));
    assert_eq!(open.input, Some(InputEvent::ReleaseAll));
    assert!(open.cursor_dirty);
    assert_eq!(c.handle(key(SPACE, false)), Effects::default());
    assert_eq!(c.handle(key(A, true)), Effects::default());
    let close = c.handle(key(SPACE, true));
    assert!(close.cursor_dirty);
    assert_eq!(close.input, None);
    for usage in [SPACE, A, CONTROL_LEFT, SHIFT_LEFT, ALT_LEFT] {
        assert_eq!(c.handle(key(usage, true)), Effects::default());
        assert_eq!(c.handle(key(usage, false)), Effects::default());
    }
    assert_eq!(
        c.handle(key(A, true)).input,
        Some(InputEvent::Key {
            usage: A,
            down: true
        })
    );
}

#[test]
fn clicking_the_menu_releases_the_host_and_escape_stays_local() {
    let mut c = controller(None);
    assert!(c.handle(key(A, true)).input.is_some());
    let press = c.handle(menu_button(true));
    assert_eq!(press.capture, Some(true));
    assert_eq!(press.input, None);
    let open = c.handle(menu_button(false));
    assert_eq!(open.input, Some(InputEvent::ReleaseAll));
    assert_eq!(open.capture, Some(false));
    assert_eq!(c.handle(Event::Move(at(10, 10))).input, None);
    assert_eq!(c.handle(key(ESC, true)).input, None);
    assert_eq!(c.handle(key(ESC, false)).input, None);
    assert_eq!(c.handle(key(A, false)).input, None);
    assert!(c.handle(Event::Move(at(10, 10))).input.is_some());
}

#[test]
fn losing_focus_clears_modifiers_buttons_and_pending_menu_drag() {
    let mut c = controller(None);
    chord(&mut c);
    assert!(
        c.handle(button(MouseButton::Right, true, at(10, 10)))
            .input
            .is_some()
    );
    assert_eq!(c.handle(menu_button(true)).capture, Some(true));
    let lost = c.handle(Event::LostFocus);
    assert_eq!(lost.input, Some(InputEvent::ReleaseAll));
    assert_eq!(lost.capture, Some(false));
    assert!(lost.cursor_dirty);
    assert_eq!(
        c.handle(button(MouseButton::Right, false, at(10, 10)))
            .input,
        None
    );
    assert_eq!(c.handle(menu_button(false)).input, None);
    assert_eq!(
        c.handle(key(SPACE, true)).input,
        Some(InputEvent::Key {
            usage: SPACE,
            down: true
        })
    );
}

#[test]
fn host_release_bypasses_menu_and_keeps_capture_for_other_buttons() {
    let mut c = controller(None);
    for button_id in [MouseButton::Right, MouseButton::Left] {
        let press = c.handle(button(button_id, true, at(799, 550)));
        assert_eq!(press.capture, Some(true));
        assert_eq!(
            press.input,
            Some(InputEvent::Button {
                button: button_id,
                down: true,
                x: (1598 * 65535u32 / 1599) as u16,
                y: u16::MAX
            })
        );
    }
    let release = c.handle(button(MouseButton::Right, false, at(400, 22)));
    assert_eq!(
        release.input,
        Some(InputEvent::Button {
            button: MouseButton::Right,
            down: false,
            x: (800 * 65535u32 / 1599) as u16,
            y: 0
        })
    );
    assert_eq!(release.capture, Some(true));
    let release = c.handle(menu_button(false));
    assert!(matches!(
        release.input,
        Some(InputEvent::Button {
            button: MouseButton::Left,
            down: false,
            ..
        })
    ));
    assert_eq!(release.capture, Some(false));
    assert_eq!(
        c.handle(button(MouseButton::Right, true, at(400, 22)))
            .input,
        None
    );
    assert_eq!(
        c.handle(button(MouseButton::Right, false, at(0, 100)))
            .input,
        None
    );
}

#[test]
fn a_drag_goes_on_in_the_window_under_the_pointer() {
    let mut c = controller(None);
    assert_eq!(
        c.handle(Event::Move(over_another(5))).through,
        None,
        "nothing is dragged yet"
    );
    let press = c.handle(button(MouseButton::Left, true, at(799, 100)));
    assert_eq!(press.through, None);

    let across = c.handle(Event::Move(over_another(5)));
    assert_eq!(across.input, Some(InputEvent::PointerMove { x: 5, y: 7 }));
    assert_eq!(across.through, Some(2));
    assert_eq!(c.handle(Event::Move(over_another(5))), Effects::default());

    // The same numbers back on this window's own picture are another place.
    let origin = c.handle(Event::Move(Position {
        elsewhere: Some(Spot {
            slot: 2,
            x: 0,
            y: 0,
        }),
        ..at(0, 100)
    }));
    assert_eq!(origin.through, Some(2));
    let back = c.handle(Event::Move(at(0, 100)));
    assert_eq!(back.input, Some(InputEvent::PointerMove { x: 0, y: 0 }));
    assert_eq!(back.through, None);

    let release = c.handle(button(MouseButton::Left, false, over_another(9)));
    assert_eq!(
        release.input,
        Some(InputEvent::Button {
            button: MouseButton::Left,
            down: false,
            x: 9,
            y: 7
        })
    );
    assert_eq!(release.through, Some(2));
    assert_eq!(release.capture, Some(false));
}

#[test]
fn dragging_the_menus_button_stays_in_its_window() {
    let mut c = controller(None);
    assert_eq!(c.handle(menu_button(true)).capture, Some(true));
    let moved = c.handle(Event::Move(over_another(5)));
    assert_eq!((moved.input, moved.through), (None, None));
    let release = c.handle(button(MouseButton::Left, false, over_another(5)));
    assert_eq!((release.input, release.through), (None, None));
}

#[test]
fn menu_drag_saves_the_fractional_centre_only_on_release() {
    let mut c = controller(None);
    assert!(c.handle(menu_button(true)).cursor_dirty);
    let end = at(200, 300);
    let drag = c.handle(Event::Move(end));
    assert!(drag.cursor_dirty);
    assert_eq!(drag.action, None);
    assert_eq!(drag.input, None);
    let release = c.handle(button(MouseButton::Left, false, end));
    assert_eq!(release.action, Some(Action::SaveMenuButton((0.25, 0.5))));
    assert_eq!(release.input, None);
    assert_eq!(release.capture, Some(false));
}

#[test]
fn moves_deduplicate_after_letterboxing_and_reset_on_focus_loss() {
    let mut c = controller(None);
    let first = Some(InputEvent::PointerMove { x: 0, y: 0 });
    assert_eq!(c.handle(Event::Move(at(0, 100))).input, first);
    assert_eq!(c.handle(Event::Move(at(0, 50))).input, None);
    assert_eq!(
        c.handle(Event::LostFocus).input,
        Some(InputEvent::ReleaseAll)
    );
    assert_eq!(c.handle(Event::Move(at(0, 50))).input, first);
}

#[test]
fn scrolling_over_the_menu_never_accumulates_host_wheel_fractions() {
    let mut c = controller(None);
    let half = |at: Position| Event::Scroll {
        at: Some(at.point),
        delta: Delta::Fractional {
            dx: 0.,
            dy: 0.2,
            precise: true,
        },
    };
    let video = at(20, 200);
    assert_eq!(c.handle(half(at(400, 22))).input, None);
    assert_eq!(c.handle(half(video)).input, None);
    assert_eq!(
        c.handle(half(video)).input,
        Some(InputEvent::Scroll { dx: 0, dy: 1 })
    );
    assert_eq!(c.handle(half(video)).input, None);
    assert!(c.handle(menu_button(true)).cursor_dirty);
    assert_eq!(
        c.handle(menu_button(false)).input,
        Some(InputEvent::ReleaseAll)
    );
    let wheel = || Event::Scroll {
        at: Some(video.point),
        delta: Delta::Wheel(0, 120),
    };
    assert_eq!(c.handle(wheel()).input, None);
    assert!(c.handle(key(ESC, true)).cursor_dirty);
    assert_eq!(c.handle(half(video)).input, None);
    assert_eq!(
        c.handle(wheel()).input,
        Some(InputEvent::Scroll { dx: 0, dy: 120 })
    );
}

#[test]
fn menu_keys_and_shortcuts_request_the_same_window_operations() {
    let mut c = controller(None);
    assert!(c.handle(menu_button(true)).cursor_dirty);
    assert_eq!(
        c.handle(menu_button(false)).input,
        Some(InputEvent::ReleaseAll)
    );
    let down = 0x51;
    let enter = 0x28;
    assert_eq!(c.handle(key(down, true)).input, None);
    assert_eq!(c.handle(key(down, false)).input, None);
    let fullscreen = c.handle(key(enter, true));
    assert_eq!(
        fullscreen.action,
        Some(Action::Window(Command::ToggleFullscreen))
    );
    assert_eq!(fullscreen.input, None);
    assert_eq!(c.handle(key(enter, false)).input, None);
    assert_eq!(c.handle(key(down, true)).input, None);
    let disconnect = c.handle(key(enter, true));
    assert!(disconnect.cursor_dirty);
    assert_eq!(disconnect.action, Some(Action::Window(Command::Disconnect)));
    assert_eq!(c.handle(key(enter, false)).input, None);
    chord(&mut c);
    assert_eq!(c.handle(key(enter, true)), fullscreen);
    assert_eq!(c.handle(key(0x14, true)).action, disconnect.action);
}
