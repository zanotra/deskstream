//! The macstream host. Pure decisions (bitstream conversion, sizing, input sequencing, the local
//! control protocol) build and test on any OS; capture, encoding, input injection and the menu bar
//! app need macOS.

pub mod bitstream;
#[cfg(unix)]
pub mod control;
pub mod input_state;
pub mod sizing;

#[cfg(target_os = "macos")]
pub mod mac;
