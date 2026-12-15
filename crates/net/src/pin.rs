//! The PIN a host shows while pairing and a person types on the client.

use std::fmt;
use std::str::FromStr;

use rand::RngExt;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Six digits, shown as "123 456" and accepted with or without the space, or with a dash. Debug
/// output hides the digits, so a PIN cannot leak into a log by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Pin([u8; 6]);

impl Pin {
    pub fn random() -> Self {
        let mut digits = [0u8; 6];
        for digit in &mut digits {
            *digit = b'0' + rand::rng().random_range(0..10u8);
        }
        Self(digits)
    }

    /// The digits alone, as SPAKE2 takes them.
    pub(crate) fn digits(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = |bytes: &[u8]| {
            bytes
                .iter()
                .map(|&byte| char::from(byte))
                .collect::<String>()
        };
        write!(f, "{} {}", text(&self.0[..3]), text(&self.0[3..]))
    }
}

impl fmt::Debug for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pin(******)")
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("a PIN is six digits")]
pub struct BadPin;

impl FromStr for Pin {
    type Err = BadPin;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut digits = [0u8; 6];
        let mut count = 0;
        for byte in text
            .bytes()
            .filter(|&byte| !byte.is_ascii_whitespace() && byte != b'-')
        {
            if !byte.is_ascii_digit() || count == digits.len() {
                return Err(BadPin);
            }
            digits[count] = byte;
            count += 1;
        }
        if count == digits.len() {
            Ok(Self(digits))
        } else {
            Err(BadPin)
        }
    }
}

impl Serialize for Pin {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Pin {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_read_as_typed_and_show_with_a_space() {
        for typed in ["123456", "123 456", " 123-456 ", "12 34 56"] {
            assert_eq!(typed.parse::<Pin>().unwrap().to_string(), "123 456");
        }
        for typed in ["12345", "1234567", "12a456", "١٢٣٤٥٦", ""] {
            assert_eq!(typed.parse::<Pin>(), Err(BadPin), "{typed}");
        }
        assert_eq!(
            format!("{:?}", "123456".parse::<Pin>().unwrap()),
            "Pin(******)"
        );
    }

    #[test]
    fn random_pins_are_six_digits() {
        for _ in 0..100 {
            let pin = Pin::random();
            assert!(pin.digits().iter().all(u8::is_ascii_digit));
            assert_eq!(pin.to_string().parse::<Pin>().unwrap(), pin);
        }
    }
}
