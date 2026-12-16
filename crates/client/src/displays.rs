//! Choosing among a host's displays: by the number the host's order gives them, from 1, or by
//! name, and stepping from one to the next.

use macstream_proto::control::{Display, DisplayId};

/// A display named on the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// From 1, in the host's order: left to right, then top to bottom.
    Number(usize),
    /// The display's name, whatever its case.
    Name(String),
}

impl std::str::FromStr for Choice {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        if text.is_empty() {
            return Err("name a display by its number or its name".to_owned());
        }
        Ok(match text.parse::<usize>() {
            Ok(0) => return Err("displays are numbered from 1".to_owned()),
            Ok(number) => Self::Number(number),
            Err(_) => Self::Name(text.to_owned()),
        })
    }
}

/// The display `choice` names among `displays`, or why none matches.
pub fn pick(displays: &[Display], choice: &Choice) -> Result<DisplayId, String> {
    let found = match choice {
        Choice::Number(number) => numbered_at(displays, *number),
        Choice::Name(name) => displays
            .iter()
            .find(|display| display.name.eq_ignore_ascii_case(name))
            .map(|display| display.id),
    };
    found.ok_or_else(|| {
        let wanted = match choice {
            Choice::Number(number) => format!("display {number}"),
            Choice::Name(name) => format!("a display named {name}"),
        };
        format!("the host has no {wanted}; it has {}", numbered(displays))
    })
}

/// The display after `current` in the host's order, wrapping round; None with fewer than two.
pub fn next(displays: &[Display], current: DisplayId) -> Option<DisplayId> {
    if displays.len() < 2 {
        return None;
    }
    let at = displays.iter().position(|display| display.id == current);
    let next = at.map_or(0, |at| (at + 1) % displays.len());
    Some(displays[next].id)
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
        assert_eq!(pick(&displays, &Choice::Number(1)), Ok(DisplayId(5)));
        assert_eq!(
            pick(&displays, &"virtual 1".parse().unwrap()),
            Ok(DisplayId(1))
        );
        assert_eq!(
            pick(&displays, &Choice::Number(3)),
            Err("the host has no display 3; it has 1 Virtual 2, 2 Virtual 1".to_owned())
        );
        assert!(pick(&displays, &"LG".parse().unwrap()).is_err());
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
        assert_eq!(numbered_at(&displays, 2), Some(DisplayId(1)));
        assert_eq!(numbered_at(&displays, 0), None);
        assert_eq!(numbered_at(&displays, 3), None);
        assert_eq!(
            label(&displays, DisplayId(1)).as_deref(),
            Some("display 2 of 2 (Virtual 1)")
        );
        assert_eq!(numbered(&[]), "no displays");
    }
}
