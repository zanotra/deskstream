use super::*;
use InputEvent::*;
use UiAction as A;

fn host() -> HostRow {
    HostRow {
        name: "Studio".into(),
        detail: "192.168.1.1".into(),
        machine: Glyph::Compact,
        history: "M0 10 L56 15".into(),
        action: "Connect".into(),
        action_glyph: Glyph::Play,
        action_primary: true,
        can_act: true,
        tone: Tone::Ok,
        ..Default::default()
    }
}
fn setting(control: Control, id: &str) -> SettingRow {
    SettingRow {
        control,
        id: id.into(),
        label: id.into(),
        options: vec!["Low".into(), "High".into()],
        value: "Low".into(),
        ..Default::default()
    }
}
fn ready(state: ViewState) -> LauncherView {
    let mut view = LauncherView::new(state);
    render(&mut view);
    view
}
fn render(view: &mut LauncherView) {
    view.render(540, 860, 1., Instant::now())
        .expect("dirty view");
}
fn bounds(view: &LauncherView, id: impl Into<FocusId>) -> Rect {
    let id = id.into();
    view.hits
        .iter()
        .find(|h| h.id == id)
        .unwrap_or_else(|| panic!("missing {id:?}"))
        .rect
}
fn click(view: &mut LauncherView, id: impl Into<FocusId>) -> Vec<A> {
    let r = bounds(view, id);
    let (x, y) = (r.x + r.w / 2., r.cy());
    let mut actions = view.input(PointerDown { x, y });
    actions.extend(view.input(PointerUp { x, y }));
    actions
}
fn key(key: Key) -> InputEvent {
    KeyDown {
        key,
        shift: false,
        command: false,
    }
}
fn command(key: Key) -> InputEvent {
    KeyDown {
        key,
        shift: false,
        command: true,
    }
}

#[test]
fn renders_every_page_and_setup_step_in_both_themes() {
    for light in [false, true] {
        for (page, step) in [
            (Page::Hosts, SetupStep::Role),
            (Page::Hosts, SetupStep::Ready),
            (Page::Pair, SetupStep::Role),
            (Page::Settings, SetupStep::Role),
            (Page::Section, SetupStep::Role),
            (Page::Device, SetupStep::Role),
            (Page::Host, SetupStep::Role),
            (Page::Setup, SetupStep::Role),
            (Page::Setup, SetupStep::Permissions),
            (Page::Setup, SetupStep::Ready),
        ] {
            let mut view = LauncherView::new(ViewState {
                page,
                setup_step: step,
                light_theme: light,
                is_macos: true,
                hosts: if step == SetupStep::Ready {
                    vec![host()]
                } else {
                    vec![]
                },
                sections: vec![SectionLink {
                    title: "Video".into(),
                    summary: "Highest quality".into(),
                }],
                section_rows: vec![setting(Control::Choice, "Mode")],
                device_rows: vec![setting(Control::Toggle, "Enabled")],
                host_enabled: true,
                host_running: true,
                host_status: "LISTENING".into(),
                host_address: "10.0.0.1".into(),
                host_pin: "123 456".into(),
                ..Default::default()
            });
            let frame = view.render(450, 550, 1.25, Instant::now()).expect("frame");
            let bg = frame.pixels()[0];
            let body = &frame.pixels()[450 * 50..450 * 470];
            assert!(
                body.iter().filter(|&&c| c != bg).count() > 100,
                "{page:?} {step:?}"
            );
            assert!(body.iter().all(|c| c.alpha() == 255));
        }
    }
}

#[test]
fn selects_and_connects_but_double_click_never_disconnects() {
    let mut v = ready(ViewState {
        hosts: vec![host()],
        ..Default::default()
    });
    assert!(click(&mut v, FocusId::Card(0)).is_empty());
    assert_eq!(v.state().selected, 0);
    render(&mut v);
    let r = bounds(&v, A::Act(0));
    assert_eq!(click(&mut v, A::Act(0)), [A::Act(0)]);
    let mut s = v.state().clone();
    s.hosts[0].action_primary = false;
    s.hosts[0].action = "Disconnect".into();
    v.set_state(s);
    render(&mut v);
    let (x, y) = (r.x + 40., r.cy());
    assert!(v.input(PointerDoubleClick { x, y }).is_empty());
    assert!(v.input(PointerUp { x, y }).is_empty());
    assert!(v.input(PointerDoubleClick { x: 50., y: 64. }).is_empty());
}
#[test]
fn quick_connect_tracks_the_original_card_when_the_list_moves() {
    let mut v = ready(ViewState {
        hosts: vec![host(), host()],
        selected: 0,
        ..Default::default()
    });
    let y = bounds(&v, FocusId::Card(1)).cy();
    click(&mut v, FocusId::Card(1));
    render(&mut v);
    assert_eq!(v.input(PointerDoubleClick { x: 270., y }), [A::Act(1)]);
}
#[test]
fn title_bar_excludes_actions_from_drag_and_back_returns_home() {
    let mut v = ready(ViewState {
        hosts: vec![host()],
        host_badge: "Hosting".into(),
        ..Default::default()
    });
    let bar = v.bar_regions();
    assert_eq!(bar.height, 40.);
    assert_eq!(bar.drag_from, 0.);
    assert_eq!(bar.drag_to, bounds(&v, A::OpenHost).x);
    assert_eq!(v.input(PointerDown { x: 120., y: 16. }), [A::DragWindow]);
    assert_eq!(click(&mut v, A::OpenSettings), [A::OpenSettings]);
    v.set_state(ViewState {
        page: Page::Settings,
        ..Default::default()
    });
    render(&mut v);
    assert_eq!(v.bar_regions().drag_from, 44.);
    click(&mut v, FocusId::Back);
    assert_eq!(v.state().page, Page::Hosts);
}
#[test]
fn a_mac_leaves_the_window_buttons_to_the_system() {
    let mut v = ready(ViewState {
        hosts: vec![host()],
        host_badge: "Hosting".into(),
        is_macos: true,
        ..Default::default()
    });
    assert!(
        !v.hits
            .iter()
            .any(|h| h.id == A::CloseWindow.into() || h.id == A::Minimize.into())
    );
    v.set_state(ViewState {
        page: Page::Settings,
        is_macos: true,
        ..Default::default()
    });
    render(&mut v);
    // Close, minimise and zoom end 72 points in.
    assert!(bounds(&v, FocusId::Back).x >= 76.);
    assert_eq!(v.input(PointerDown { x: 74., y: 20. }), [A::DragWindow]);
    click(&mut v, FocusId::Back);
    assert_eq!(v.state().page, Page::Hosts);
}
#[test]
fn toggle_dropdown_and_segment_dispatch_distinct_choices() {
    let mut v = ready(ViewState {
        page: Page::Section,
        section_rows: vec![
            setting(Control::Toggle, "wait"),
            setting(Control::Select, "format"),
            setting(Control::Choice, "mode"),
        ],
        ..Default::default()
    });
    let toggle = A::SettingToggled("wait".into(), true);
    assert_eq!(click(&mut v, toggle.clone()), [toggle]);
    click(&mut v, FocusId::Select("format".into()));
    render(&mut v);
    assert_eq!(v.state().open_select, "format");
    let high = A::SettingChosen("format".into(), 1);
    assert_eq!(click(&mut v, high.clone()), [high]);
    assert!(v.state().open_select.is_empty());
    render(&mut v);
    let mode = A::SettingChosen("mode".into(), 0);
    assert_eq!(click(&mut v, mode.clone()), [mode]);
}
#[test]
fn a_disabled_toggle_takes_no_input() {
    let toggle = A::SettingToggled("wait".into(), true);
    let view = |disabled| {
        ready(ViewState {
            page: Page::Section,
            section_rows: vec![SettingRow {
                disabled,
                ..setting(Control::Toggle, "wait")
            }],
            ..Default::default()
        })
    };
    let r = bounds(&view(false), toggle.clone());
    let (x, y) = (r.x + r.w / 2., r.cy());
    let press = |mut v: LauncherView| {
        let mut actions = v.input(PointerDown { x, y });
        actions.extend(v.input(PointerUp { x, y }));
        actions
    };
    assert_eq!(press(view(false)), [toggle]);
    assert!(press(view(true)).is_empty());
}
#[test]
fn wide_choice_falls_back_to_select_and_escape_closes_before_leaving() {
    let mut row = setting(Control::Choice, "mode");
    row.options
        .push("One made display for every connected monitor".into());
    let mut v = ready(ViewState {
        page: Page::Device,
        device_rows: vec![row],
        ..Default::default()
    });
    click(&mut v, FocusId::Select("mode".into()));
    assert_eq!(v.state().open_select, "mode");
    assert!(v.input(key(Key::Escape)).is_empty());
    assert!(v.state().open_select.is_empty());
    assert_eq!(v.input(key(Key::Escape)), [A::LeftPage]);
}
#[test]
fn host_copy_pair_and_inline_unpair() {
    let mut v = ready(ViewState {
        page: Page::Host,
        host_running: true,
        host_enabled: true,
        host_address: "10.0.0.1".into(),
        paired_clients: vec![PairedClientRow::default()],
        ..Default::default()
    });
    assert_eq!(click(&mut v, A::HostCopyAddress), [A::HostCopyAddress]);
    assert_eq!(click(&mut v, A::HostPair), [A::HostPair]);
    click(&mut v, FocusId::ConfirmUnpair(0));
    render(&mut v);
    assert_eq!(
        click(&mut v, A::HostClientUnpair(0)),
        [A::HostClientUnpair(0)]
    );
    assert_eq!(v.state().confirming_unpair, -1);
}
#[test]
fn address_selection_unicode_clipboard_and_pin_submit() {
    let mut v = ready(ViewState {
        page: Page::Pair,
        ..Default::default()
    });
    click(&mut v, FocusId::Field(Field::Address));
    assert_eq!(v.cursor(), CursorKind::Text);
    v.input(TextInput("áMac!".into()));
    v.input(key(Key::Home));
    v.input(key(Key::Delete));
    v.input(key(Key::End));
    v.input(key(Key::Backspace));
    v.input(key(Key::Left));
    v.input(KeyDown {
        key: Key::Right,
        shift: true,
        command: false,
    });
    assert_eq!(v.input(command(Key::C)), [A::CopyText("c".into())]);
    v.input(command(Key::A));
    assert_eq!(v.input(command(Key::X)), [A::CopyText("Mac".into())]);
    assert_eq!(v.input(command(Key::V)), [A::RequestPaste]);
    v.input(Paste("studio.local\r\n".into()));
    assert_eq!(v.state().pair_address, "studio.local");
    v.input(key(Key::Enter));
    v.input(TextInput("123456".into()));
    assert_eq!(
        v.input(key(Key::Enter)),
        [A::Pair("studio.local".into(), "123456".into())]
    );
}
#[test]
fn number_changes_are_buffered_until_enter_or_blur() {
    let mut number = setting(Control::Number, "bitrate");
    number.value = "40".into();
    let mut v = ready(ViewState {
        page: Page::Section,
        section_rows: vec![number],
        ..Default::default()
    });
    for submit in [key(Key::Enter), FocusChanged(false)] {
        click(&mut v, FocusId::Field(Field::Number("bitrate".into())));
        v.input(command(Key::A));
        assert_eq!(
            v.input(Paste("75".into())),
            [A::SettingTyped("bitrate".into(), "75".into())]
        );
        render(&mut v);
        assert_eq!(
            v.input(submit),
            [A::SettingEntered("bitrate".into(), "75".into())]
        );
        assert!(v.input(FocusChanged(false)).is_empty());
    }
}
#[test]
fn tab_shift_tab_and_keyboard_activation() {
    let mut v = ready(ViewState::default());
    v.input(key(Key::Tab));
    assert_eq!(v.input(key(Key::Space)), [A::OpenSettings]);
    v.input(KeyDown {
        key: Key::Tab,
        shift: true,
        command: false,
    });
    v.input(key(Key::Enter));
    assert_eq!(v.state().page, Page::Pair);
}
#[test]
fn wheel_and_thumb_stay_in_bounds_and_offscreen_loader_sleeps() {
    let mut hosts = vec![host(); 16];
    hosts.push(HostRow {
        glyph: Glyph::Loader,
        status: "CHECKING".into(),
        ..host()
    });
    let mut v = ready(ViewState {
        hosts,
        ..Default::default()
    });
    assert!(!v.needs_animation());
    v.input(Scroll { delta_y: 1e6 });
    render(&mut v);
    assert!(v.needs_animation());
    assert_eq!(v.input.scroll, v.max_scroll);
    let thumb = bounds(&v, FocusId::Thumb);
    assert!((thumb.y + thumb.h - v.bottom).abs() < 0.01);
    v.input(PointerDown {
        x: 535.,
        y: thumb.cy(),
    });
    v.input(PointerMoved { x: 535., y: -2000. });
    assert_eq!(v.input.scroll, 0.);
    render(&mut v);
    assert!(!v.needs_animation());
}
#[test]
fn idle_frames_are_skipped_and_motion_preference_stops_spinner() {
    let mut v = ready(ViewState::default());
    v.set_state(v.state().clone());
    assert!(v.render(540, 860, 1., Instant::now()).is_none());
    let mut s = ViewState {
        page: Page::Pair,
        pairing: true,
        ..Default::default()
    };
    v.set_state(s.clone());
    let now = Instant::now();
    let pixels = v
        .render(540, 860, 1., now)
        .expect("spinner")
        .data()
        .to_vec();
    assert!(v.needs_animation());
    let next = v
        .render(540, 860, 1., now + Duration::from_millis(250))
        .expect("spin");
    assert_ne!(pixels.as_slice(), next.data());
    s.reduced_motion = true;
    v.set_state(s);
    render(&mut v);
    assert!(!v.needs_animation());
    assert!(v.render(540, 860, 1., Instant::now()).is_none());
}

#[test]
fn keyboard_focus_tracks_the_updated_switch_value() {
    let mut v = ready(ViewState {
        page: Page::Host,
        ..Default::default()
    });
    click(&mut v, A::HostToggled(true));
    v.set_state(ViewState {
        page: Page::Host,
        host_enabled: true,
        ..Default::default()
    });
    render(&mut v);
    assert_eq!(v.input(key(Key::Space)), [A::HostToggled(false)]);
}

#[test]
fn client_reordering_cancels_a_press_in_progress() {
    let mut s = ViewState {
        page: Page::Host,
        paired_clients: vec![PairedClientRow {
            fingerprint: "old".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut v = ready(s.clone());
    let r = bounds(&v, A::HostClientClipboard(0, true));
    let (x, y) = (r.x + 10., r.cy());
    v.input(PointerDown { x, y });
    s.paired_clients[0].fingerprint = "new".into();
    v.set_state(s);
    render(&mut v);
    assert!(v.input(PointerUp { x, y }).is_empty());
}

#[test]
fn card_confirmation_is_required_to_forget() {
    let mut v = ready(ViewState {
        hosts: vec![host()],
        selected: 0,
        ..Default::default()
    });
    assert!(click(&mut v, FocusId::ConfirmForget(true)).is_empty());
    render(&mut v);
    assert!(v.state().confirming_forget);
    assert_eq!(click(&mut v, A::Forget(0)), [A::Forget(0)]);
    assert!(!v.state().confirming_forget);
}

fn available() -> UpdateView {
    UpdateView {
        badge: true,
        stage: UpdateStage::Available,
        title: "DeskStream 9.0.0 is available".into(),
        detail: "You have 0.3.0. DeskStream restarts to finish.".into(),
        action: "Update".into(),
        ..Default::default()
    }
}

#[test]
fn the_update_icon_opens_its_popup_above_it_and_a_press_outside_closes_it() {
    let mut v = ready(ViewState {
        hosts: vec![host()],
        version: "0.3.0".into(),
        // Each click here is its own, however soon after the last.
        double_click_ms: 0,
        ..Default::default()
    });
    assert!(v.hits.iter().all(|h| h.id != FocusId::UpdateIcon));
    let mut s = v.state().clone();
    s.update = available();
    v.set_state(s);
    render(&mut v);
    let icon = bounds(&v, FocusId::UpdateIcon);
    assert!(click(&mut v, FocusId::UpdateIcon).is_empty());
    render(&mut v);
    let popup = bounds(&v, FocusId::Popup);
    assert!(
        popup.y + popup.h < icon.y && popup.x >= 8.,
        "{popup:?} {icon:?}"
    );
    assert_eq!(click(&mut v, A::Update), [A::Update]);
    assert_eq!(click(&mut v, A::OpenReleaseNotes), [A::OpenReleaseNotes]);
    // A press on the popup's own panel keeps it, as does nothing reaching the card beneath.
    let (x, y) = (popup.x + 4., popup.y + 4.);
    assert!(v.input(PointerDown { x, y }).is_empty());
    v.input(PointerUp { x, y });
    render(&mut v);
    assert!(v.input.popup.is_some());
    // The icon toggles it shut, and Escape closes it before leaving anything.
    click(&mut v, FocusId::UpdateIcon);
    render(&mut v);
    assert!(v.input.popup.is_none());
    click(&mut v, FocusId::UpdateIcon);
    render(&mut v);
    assert!(v.input(key(Key::Escape)).is_empty());
    assert!(v.input.popup.is_none());
    click(&mut v, FocusId::UpdateIcon);
    render(&mut v);
    v.input(PointerDown { x: 270., y: 60. });
    assert!(v.input.popup.is_none());
}

#[test]
fn check_now_opens_the_popup_beside_it() {
    let mut v = ready(ViewState {
        page: Page::Section,
        section_rows: vec![setting(Control::Update, "version")],
        update: UpdateView {
            stage: UpdateStage::Checking,
            title: "Checking for updates…".into(),
            ..Default::default()
        },
        ..Default::default()
    });
    let button = bounds(&v, A::CheckForUpdates);
    assert_eq!(click(&mut v, A::CheckForUpdates), [A::CheckForUpdates]);
    render(&mut v);
    let popup = bounds(&v, FocusId::Popup);
    // The button sits near the top, so the popup opens below it, its right edge on the button's.
    assert!(popup.y > button.y + button.h, "{popup:?} {button:?}");
    assert_eq!(popup.x + popup.w, button.x + button.w);
    assert!(v.hits.iter().all(|h| h.id != A::Update.into()));

    let mut s = v.state().clone();
    s.update = available();
    v.set_state(s);
    render(&mut v);
    assert!(v.input.popup.is_some(), "the popup follows the answer");
    assert_eq!(click(&mut v, A::Update), [A::Update]);
}

#[test]
fn every_update_stage_draws_in_both_themes() {
    for light in [false, true] {
        for stage in [
            UpdateStage::Checking,
            UpdateStage::Latest,
            UpdateStage::Available,
            UpdateStage::Downloading,
            UpdateStage::Ready,
            UpdateStage::Installing,
            UpdateStage::Installed,
            UpdateStage::Failed,
        ] {
            let mut v = ready(ViewState {
                light_theme: light,
                update: UpdateView {
                    stage,
                    progress: Some(0.4),
                    // The longest label.
                    action: "End and update".into(),
                    ..available()
                },
                ..Default::default()
            });
            click(&mut v, FocusId::UpdateIcon);
            let frame = v.render(720, 880, 2., Instant::now()).expect("frame");
            assert!(frame.pixels().iter().all(|c| c.alpha() == 255));
            let popup = bounds(&v, FocusId::Popup);
            assert!(
                popup.x >= 8. && popup.x + popup.w <= 352.,
                "{stage:?} {popup:?}"
            );
            if stage != UpdateStage::Installing {
                let notes = bounds(&v, A::OpenReleaseNotes);
                assert!(notes.x >= popup.x + 8., "{stage:?} {popup:?} {notes:?}");
            }
            assert!(
                popup.y >= 0. && popup.y + popup.h <= 440.,
                "{stage:?} {popup:?}"
            );
        }
    }
}

#[test]
fn the_tallest_everyday_pages_fit_the_default_window() {
    use crate::host_ui::HostViewState;
    use crate::pages;
    use deskstream_client::settings::{Bitrate, DeviceSettings, Format, Settings};
    use deskstream_net::identity::Fingerprint;
    use deskstream_net::store::PairedClient;

    let [office, laptop] = [1, 2].map(|byte| Fingerprint([byte; 32]));
    let mut settings = Settings::default();
    // Each override adds a line naming the default it replaces.
    settings.set_device(
        office,
        DeviceSettings {
            format: Some(Format::Auto),
            bitrate: Some(Bitrate::Limit(40)),
            sound: Some(false),
            ..Default::default()
        },
    );
    let device = ViewState {
        page: Page::Device,
        device_purpose: "Mac Studio".into(),
        device_rows: pages::device_rows(&settings, office),
        ..Default::default()
    };
    let mut host = ViewState {
        page: Page::Host,
        is_macos: true,
        perm_screen_recording: true,
        perm_accessibility: true,
        host_rows: pages::host_rows(&settings, false),
        ..Default::default()
    };
    let paired = [office, laptop].map(|fingerprint| PairedClient {
        name: "Office PC".into(),
        fingerprint,
        paired_at: 0,
        share_clipboard: true,
    });
    HostViewState {
        enabled: true,
        running: true,
        address: "192.0.2.21".into(),
        session_client: Some("Office PC".into()),
        ..Default::default()
    }
    .populate(&mut host, &paired, Some(office));

    for state in [device, host] {
        let page = state.page;
        let mut view = LauncherView::new(state);
        view.render(
            crate::DEFAULT_WIDTH as u32,
            crate::DEFAULT_HEIGHT as u32,
            1.,
            Instant::now(),
        );
        assert_eq!(view.max_scroll, 0., "{page:?} scrolls");
    }
}
