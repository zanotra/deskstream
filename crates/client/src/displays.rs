//! Choosing among a host's displays: by the number the host's order gives them, from 1, or by
//! name, and stepping from one to the next; or a display the host makes for the session; and
//! which open in windows of their own at connect.

use deskstream_proto::control::{
    Display, DisplayId, MAX_MADE_DISPLAYS, Target, VIRTUAL_PIXELS_MAX, VIRTUAL_REFRESH_HZ,
    VirtualMode,
};

use crate::session::Screen;
use crate::settings::MadeDisplays;

/// A display named on the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// From 1, in the host's order: left to right, then top to bottom.
    Number(usize),
    /// The display's name, whatever its case.
    Name(String),
    /// One the host makes for the session: of this shape, or sized to this PC's monitor.
    Made(Option<VirtualMode>),
}

/// What a session asks the host to show, once the host's displays are known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wanted {
    Display(DisplayId),
    Made(Option<VirtualMode>),
}

impl Wanted {
    /// What to ask for, a made display of `sized` when no shape was given.
    pub fn target(self, sized: VirtualMode) -> Target {
        match self {
            Self::Display(id) => Target::Display(id),
            Self::Made(mode) => Target::Virtual(mode.unwrap_or(sized)),
        }
    }
}

/// A made display with as many points as `monitor` has pixels, so the Mac's desktop has the
/// monitor's room, at two pixels per point for sharp text when the host allows that many.
pub fn sized_to(monitor: (u32, u32), refresh_hz: u32) -> VirtualMode {
    let doubled = (monitor.0.saturating_mul(2), monitor.1.saturating_mul(2));
    VirtualMode {
        width: monitor.0,
        height: monitor.1,
        refresh_hz: refresh_hz.clamp(*VIRTUAL_REFRESH_HZ.start(), *VIRTUAL_REFRESH_HZ.end()),
        hidpi: doubled.0 <= VIRTUAL_PIXELS_MAX.0 && doubled.1 <= VIRTUAL_PIXELS_MAX.1,
    }
}

/// The displays for the host to make as a session starts, by `made`, for `monitors`: this PC's,
/// the one the window opens on first, so the session opens on its display. Shapes no host makes,
/// as a hand-edited settings file can hold, are left out.
pub fn to_make(made: MadeDisplays, monitors: &[Screen]) -> Vec<VirtualMode> {
    let modes: Vec<VirtualMode> = match made {
        MadeDisplays::Off => Vec::new(),
        MadeDisplays::PerMonitor => monitors
            .iter()
            .map(|screen| sized_to((screen.width, screen.height), screen.refresh))
            .collect(),
        MadeDisplays::Count {
            count,
            width,
            height,
            refresh_hz,
        } => vec![sized_to((width, height), refresh_hz); (count as usize).min(MAX_MADE_DISPLAYS)],
    };
    modes
        .into_iter()
        .filter(|mode| match mode.check() {
            Ok(()) => true,
            Err(reason) => {
                tracing::warn!(%mode, %reason, "not asking for a made display");
                false
            }
        })
        .take(MAX_MADE_DISPLAYS)
        .collect()
}

/// What to tell the person when the host made fewer displays than asked for, `made` being what it
/// made of each, or None when it made them all.
pub fn made_notice(makes_displays: bool, made: &[Option<DisplayId>]) -> Option<String> {
    let (asked, count) = (made.len(), made.iter().flatten().count());
    if count == asked {
        None
    } else if !makes_displays {
        Some("This device cannot make displays; the session shows its own".to_owned())
    } else {
        Some(format!(
            "The device made {count} of the {asked} displays asked for"
        ))
    }
}

impl std::str::FromStr for Choice {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        if text.is_empty() {
            return Err("name a display by its number or its name".to_owned());
        }
        if text.eq_ignore_ascii_case("virtual") {
            return Ok(Self::Made(None));
        }
        if let Some(shape) = text.strip_prefix("virtual=") {
            return shape.parse().map(|mode| Self::Made(Some(mode)));
        }
        Ok(match text.parse::<usize>() {
            Ok(0) => return Err("displays are numbered from 1".to_owned()),
            Ok(number) => Self::Number(number),
            Err(_) => Self::Name(text.to_owned()),
        })
    }
}

/// What `choice` names among `displays` of a host that can make displays or not, or why
/// nothing matches.
pub fn pick(displays: &[Display], makes_displays: bool, choice: &Choice) -> Result<Wanted, String> {
    let (found, wanted) = match choice {
        Choice::Made(_) if !makes_displays => {
            return Err("the host cannot make a display for a session".to_owned());
        }
        Choice::Made(mode) => {
            if let Some(mode) = mode {
                mode.check()?;
            }
            return Ok(Wanted::Made(*mode));
        }
        Choice::Number(number) => (numbered_at(displays, *number), format!("display {number}")),
        Choice::Name(name) => (
            displays
                .iter()
                .find(|display| display.name.eq_ignore_ascii_case(name))
                .map(|display| display.id),
            format!("a display named {name}"),
        ),
    };
    found
        .map(Wanted::Display)
        .ok_or_else(|| format!("the host has no {wanted}; it has {}", numbered(displays)))
}

/// The display after `current` in the host's order, wrapping round, or the first when `current`
/// is not listed, as a display made a moment ago may not be yet. None when that is `current`
/// itself.
pub fn next(displays: &[Display], current: DisplayId) -> Option<DisplayId> {
    let at = displays.iter().position(|display| display.id == current);
    let next = at.map_or(0, |at| (at + 1) % displays.len());
    displays
        .get(next)
        .map(|display| display.id)
        .filter(|&id| id != current)
}

/// [`next`] among the displays no other window shows, those in `elsewhere`.
pub fn next_free(
    displays: &[Display],
    current: DisplayId,
    elsewhere: &[DisplayId],
) -> Option<DisplayId> {
    let free: Vec<Display> = displays
        .iter()
        .filter(|display| !elsewhere.contains(&display.id))
        .cloned()
        .collect();
    next(&free, current)
}

/// Which displays open in windows of their own at connect, and where, as the host makes those
/// asked for: full screen on each monitor with no window, in turn, then beside the session's
/// window, as None. The made ones come first, in the order asked for, then the host's others in
/// its order, once it has said what became of every one asked for.
pub struct AtConnect<M> {
    /// Displays asked for, and how many of them the host has answered.
    asked: usize,
    answered: usize,
    /// Windows still to open.
    windows: usize,
    free: std::vec::IntoIter<M>,
    all_answered: bool,
}

/// What [`AtConnect::next`] found due.
#[derive(Debug, PartialEq, Eq)]
pub struct Due<M> {
    pub windows: Vec<(DisplayId, Option<M>)>,
    /// The host has just answered the last display asked for.
    pub last: bool,
}

impl<M> AtConnect<M> {
    /// `windows` in all with the session's, for a session that asked for `asked` displays, on
    /// the monitors `free`.
    pub fn new(windows: usize, asked: usize, free: Vec<M>) -> Self {
        Self {
            asked,
            answered: 0,
            windows: windows.saturating_sub(1),
            free: free.into_iter(),
            all_answered: false,
        }
    }

    /// What is due now that the host answered `made` of the displays asked for and lists
    /// `listed`, which may have a made one already or not yet. A display among `shown` has a
    /// window. Each is due once.
    pub fn next(
        &mut self,
        made: &[Option<DisplayId>],
        listed: &[Display],
        shown: &[DisplayId],
    ) -> Due<M> {
        let last = !self.all_answered && made.len() >= self.asked;
        let answers = made.iter().skip(self.answered).flatten().copied();
        let others = listed
            .iter()
            .map(|display| display.id)
            .filter(|&id| last && !made.contains(&Some(id)));
        let due: Vec<DisplayId> = answers
            .chain(others)
            .filter(|id| !shown.contains(id))
            .take(self.windows)
            .collect();
        self.answered = made.len();
        self.all_answered |= last;
        self.windows -= due.len();
        let windows = due.into_iter().map(|id| (id, self.free.next())).collect();
        Due { windows, last }
    }
}

/// The display numbered `number` from 1, if the host has that many.
pub fn numbered_at(displays: &[Display], number: usize) -> Option<DisplayId> {
    displays
        .get(number.checked_sub(1)?)
        .map(|display| display.id)
}

/// `display`'s number and name, as the stats overlay shows it.
pub fn label(displays: &[Display], display: DisplayId) -> Option<String> {
    let at = displays.iter().position(|listed| listed.id == display)?;
    Some(format!(
        "display {} of {} ({})",
        at + 1,
        displays.len(),
        displays[at].name
    ))
}

/// Every display with its number, as one phrase.
pub fn numbered(displays: &[Display]) -> String {
    if displays.is_empty() {
        return "no displays".to_owned();
    }
    let names: Vec<String> = displays
        .iter()
        .enumerate()
        .map(|(at, display)| format!("{} {}", at + 1, display.name))
        .collect();
    names.join(", ")
}

#[cfg(test)]
mod tests {
    use deskstream_proto::control::DisplayBounds;

    use super::*;

    fn displays() -> Vec<Display> {
        let display = |id, name: &str, x| Display {
            id: DisplayId(id),
            name: name.into(),
            bounds: DisplayBounds {
                x,
                y: 0,
                width: 2560,
                height: 1440,
            },
            pixels: (5120, 2880),
            refresh_hz: 60,
            main: id == 1,
            for_session: false,
            yours: false,
        };
        vec![display(5, "Virtual 2", -2560), display(1, "Virtual 1", 0)]
    }

    #[test]
    fn displays_are_chosen_by_number_or_name() {
        let displays = displays();
        assert_eq!("2".parse(), Ok(Choice::Number(2)));
        let pick = |choice: &Choice| pick(&displays, true, choice);
        assert_eq!(pick(&Choice::Number(1)), Ok(Wanted::Display(DisplayId(5))));
        assert_eq!(
            pick(&"virtual 1".parse().unwrap()),
            Ok(Wanted::Display(DisplayId(1)))
        );
        assert_eq!(
            pick(&Choice::Number(3)),
            Err("the host has no display 3; it has 1 Virtual 2, 2 Virtual 1".to_owned())
        );
        assert!(pick(&"LG".parse().unwrap()).is_err());
        assert!("0".parse::<Choice>().is_err());
        assert!(" ".parse::<Choice>().is_err());
    }

    #[test]
    fn next_goes_round_the_host_order() {
        let displays = displays();
        assert_eq!(next(&displays, DisplayId(5)), Some(DisplayId(1)));
        assert_eq!(next(&displays, DisplayId(1)), Some(DisplayId(5)));
        assert_eq!(
            next(&displays, DisplayId(9)),
            Some(DisplayId(5)),
            "a display the host stopped listing starts the order again"
        );
        assert_eq!(next(&displays[..1], DisplayId(5)), None);
        assert_eq!(
            next(&displays[..1], DisplayId(100)),
            Some(DisplayId(5)),
            "from a made display to the only listed one"
        );
        assert_eq!(next(&[], DisplayId(100)), None);
        assert_eq!(numbered_at(&displays, 2), Some(DisplayId(1)));
        assert_eq!(numbered_at(&displays, 0), None);
        assert_eq!(numbered_at(&displays, 3), None);
        assert_eq!(
            label(&displays, DisplayId(1)).as_deref(),
            Some("display 2 of 2 (Virtual 1)")
        );
        assert_eq!(numbered(&[]), "no displays");
    }

    #[test]
    fn next_free_skips_displays_other_windows_show() {
        let mut displays = displays();
        displays.push(Display {
            id: DisplayId(7),
            ..displays[0].clone()
        });
        assert_eq!(
            next_free(&displays, DisplayId(5), &[DisplayId(1)]),
            Some(DisplayId(7))
        );
        assert_eq!(
            next_free(&displays, DisplayId(7), &[DisplayId(1)]),
            Some(DisplayId(5)),
            "wrapping round past the one shown elsewhere"
        );
        assert_eq!(
            next_free(&displays, DisplayId(5), &[DisplayId(1), DisplayId(7)]),
            None,
            "every other display has a window"
        );
    }

    /// What opens at connect when the host has answered every display asked for by then.
    fn at_connect<M: Clone>(
        windows: usize,
        made: &[Option<DisplayId>],
        listed: &[Display],
        shown: DisplayId,
        free: &[M],
    ) -> Vec<(DisplayId, Option<M>)> {
        let mut at_connect = AtConnect::new(windows, made.len(), free.to_vec());
        let due = at_connect.next(made, listed, &[shown]);
        assert!(due.last);
        due.windows
    }

    #[test]
    fn windows_open_as_the_displays_asked_for_are_made() {
        let mut listed = displays();
        let (first, second, fourth) = (DisplayId(100), DisplayId(101), DisplayId(103));
        let mut at_connect = AtConnect::new(4, 4, vec!["right", "left"]);
        let mut made = vec![Some(first)];
        let due = |windows, last| Due { windows, last };
        assert_eq!(
            at_connect.next(&made, &listed, &[first]),
            due(vec![], false),
            "the host's own wait until it is known how many are made"
        );
        made.push(Some(second));
        listed.push(Display {
            id: second,
            ..listed[0].clone()
        });
        assert_eq!(
            at_connect.next(&made, &listed, &[first]),
            due(vec![(second, Some("right"))], false)
        );
        assert_eq!(
            at_connect.next(&made, &listed, &[first, second]),
            due(vec![], false),
            "nothing twice"
        );
        made.push(None);
        assert_eq!(
            at_connect.next(&made, &listed, &[first, second]),
            due(vec![], false),
            "one that was not made leaves no monitor empty"
        );
        made.push(Some(fourth));
        assert_eq!(
            at_connect.next(&made, &listed, &[first, second]),
            due(vec![(fourth, Some("left")), (DisplayId(5), None)], true),
            "the last one made, then the host's own up to four windows"
        );
        assert_eq!(
            at_connect.next(&made, &listed, &[first]),
            due(vec![], false),
            "a window closed since stays closed"
        );
    }

    #[test]
    fn a_made_display_given_a_window_meanwhile_gets_no_other() {
        let (first, second) = (DisplayId(100), DisplayId(101));
        let mut at_connect = AtConnect::new(2, 2, vec!["right"]);
        at_connect.next(&[Some(first)], &displays(), &[first]);
        assert_eq!(
            at_connect
                .next(&[Some(first), Some(second)], &displays(), &[second])
                .windows,
            [(DisplayId(5), Some("right"))],
            "the session's window moved on to the second"
        );
    }

    #[test]
    fn made_displays_fill_free_monitors_then_open_beside() {
        let made = [
            Some(DisplayId(3)),
            None,
            Some(DisplayId(4)),
            Some(DisplayId(5)),
        ];
        let listed = displays();
        assert_eq!(
            at_connect(4, &made, &listed, DisplayId(3), &["right"]),
            [
                (DisplayId(4), Some("right")),
                (DisplayId(5), None),
                (DisplayId(1), None)
            ],
            "one that was not made leaves no monitor empty"
        );
        assert_eq!(
            at_connect(4, &made, &listed, DisplayId(1), &["right", "left"]),
            [
                (DisplayId(3), Some("right")),
                (DisplayId(4), Some("left")),
                (DisplayId(5), None)
            ]
        );
        assert_eq!(
            at_connect(2, &made, &listed, DisplayId(3), &["right"]),
            [(DisplayId(4), Some("right"))],
            "the set number counts the session's window"
        );
        assert_eq!(at_connect(1, &made, &listed, DisplayId(3), &["right"]), []);
    }

    #[test]
    fn the_hosts_own_displays_open_after_the_made_ones() {
        let mut listed = displays();
        assert_eq!(
            at_connect(4, &[Some(DisplayId(3))], &listed[1..], DisplayId(3), &[]),
            [(DisplayId(1), None::<()>)],
            "one made, which the session's window shows, beside the host's only display"
        );
        let made = [Some(DisplayId(3)), Some(DisplayId(4))];
        listed.push(Display {
            id: DisplayId(4),
            ..listed[0].clone()
        });
        assert_eq!(
            at_connect(4, &made, &listed, DisplayId(3), &["right"]),
            [
                (DisplayId(4), Some("right")),
                (DisplayId(5), None),
                (DisplayId(1), None)
            ],
            "a made display opens once, listed by now or not"
        );
        assert_eq!(
            at_connect(3, &made, &listed, DisplayId(3), &["right"]),
            [(DisplayId(4), Some("right")), (DisplayId(5), None)],
            "a set number takes the made ones first"
        );
    }

    #[test]
    fn with_none_made_the_hosts_own_displays_open() {
        let mut listed = displays();
        listed.push(Display {
            id: DisplayId(7),
            ..listed[0].clone()
        });
        assert_eq!(
            at_connect(2, &[], &listed, DisplayId(1), &["right", "left"]),
            [(DisplayId(5), Some("right"))],
            "two of three, the session's own first"
        );
        assert_eq!(
            at_connect(4, &[None], &listed, DisplayId(5), &["right"]),
            [(DisplayId(1), Some("right")), (DisplayId(7), None)],
            "a host that made none of those asked shows its own"
        );
        assert_eq!(
            at_connect(4, &[], &listed[..1], DisplayId(5), &["right"]),
            []
        );
        assert_eq!(at_connect::<()>(4, &[], &[], DisplayId(1), &[]), []);
    }

    #[test]
    fn a_made_display_is_sized_to_the_monitor_unless_shaped() {
        let displays = displays();
        let sized: Choice = "virtual".parse().unwrap();
        assert_eq!(pick(&displays, true, &sized), Ok(Wanted::Made(None)));
        assert_eq!(
            pick(&displays, false, &sized),
            Err("the host cannot make a display for a session".to_owned())
        );
        assert_eq!(
            Wanted::Made(None).target(sized_to((2560, 1440), 165)),
            Target::Virtual(VirtualMode {
                width: 2560,
                height: 1440,
                refresh_hz: 165,
                hidpi: true,
            })
        );
        assert!(
            !sized_to((5120, 2880), 60).hidpi,
            "too many pixels at two per point"
        );
        let shaped: Choice = "virtual=1920x1080@60".parse().unwrap();
        assert_eq!(
            pick(&displays, true, &shaped),
            Ok(Wanted::Made(Some("1920x1080@60".parse().unwrap())))
        );
        let too_big: Choice = "virtual=9000x1080@60".parse().unwrap();
        assert!(pick(&displays, true, &too_big).is_err());
        assert!("virtual=big".parse::<Choice>().is_err());
    }

    #[test]
    fn displays_to_make_follow_the_setting_and_this_pcs_monitors() {
        let screen = |width, height, refresh| Screen {
            width,
            height,
            refresh,
        };
        let monitors = [screen(2560, 1440, 540), screen(1920, 1080, 60)];
        assert!(to_make(MadeDisplays::Off, &monitors).is_empty());
        assert_eq!(
            to_make(MadeDisplays::PerMonitor, &monitors),
            [sized_to((2560, 1440), 540), sized_to((1920, 1080), 60)]
        );
        assert_eq!(
            to_make(MadeDisplays::PerMonitor, &monitors)[0].refresh_hz,
            240
        );
        let count = |count, width| MadeDisplays::Count {
            count,
            width,
            height: 1080,
            refresh_hz: 120,
        };
        assert_eq!(
            to_make(count(3, 1920), &monitors),
            [sized_to((1920, 1080), 120); 3]
        );
        assert_eq!(to_make(count(20, 1920), &monitors).len(), MAX_MADE_DISPLAYS);
        assert!(
            to_make(count(2, 9000), &monitors).is_empty(),
            "a shape no host makes"
        );
    }

    #[test]
    fn a_notice_says_when_fewer_displays_were_made() {
        let made = Some(DisplayId(100));
        assert_eq!(made_notice(false, &[]), None);
        assert_eq!(made_notice(true, &[made, made]), None);
        assert_eq!(
            made_notice(true, &[made, None]).as_deref(),
            Some("The device made 1 of the 2 displays asked for")
        );
        assert_eq!(
            made_notice(false, &[None, None]).as_deref(),
            Some("This device cannot make displays; the session shows its own")
        );
    }
}
