//! Choosing among a host's displays: by the number the host's order gives them, from 1, or by
//! name, and stepping from one to the next; or a display the host makes for the session.

use macstream_proto::control::{
    Display, DisplayId, Target, VIRTUAL_PIXELS_MAX, VIRTUAL_REFRESH_HZ, VirtualMode,
};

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
/// is not listed, as a display made for the session is not. None when that is `current` itself.
pub fn next(displays: &[Display], current: DisplayId) -> Option<DisplayId> {
    let at = displays.iter().position(|display| display.id == current);
    let next = at.map_or(0, |at| (at + 1) % displays.len());
    displays
        .get(next)
        .map(|display| display.id)
        .filter(|&id| id != current)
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
    use macstream_proto::control::DisplayBounds;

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
}
