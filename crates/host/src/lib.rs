//! The macstream host. Pure decisions (bitstream conversion, sizing, input sequencing, pointer
//! images, the machine's kind, the local control protocol) build and test on any OS; capture,
//! encoding, input injection and the menu bar app need macOS.

pub mod bitstream;
#[cfg(unix)]
pub mod control;
pub mod cursor_image;
pub mod input_state;
pub mod machine;
pub mod sizing;

#[cfg(target_os = "macos")]
pub mod mac;
