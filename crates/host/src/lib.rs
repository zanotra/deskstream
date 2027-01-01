//! The DeskStream host. Pure decisions (bitstream conversion, sizing and what a session streams,
//! input sequencing and translation, pointer images, the machine's kind, encoder settings, the
//! local control protocol) build and test on any OS; capture, encoding, input injection and the
//! apps need macOS or Windows.

pub mod bitstream;
pub mod cli;
pub mod control;
pub mod cursor_image;
#[cfg(any(windows, test))]
mod encoding;
pub mod engine;
pub mod input_state;
pub mod machine;
#[cfg(any(target_os = "macos", test))]
mod made_displays;
pub mod nvenc;
pub mod pacing;
pub mod pointer_shape;
pub mod scroll;
pub mod sizing;
pub mod stream;
#[cfg(any(windows, test))]
mod supervisor;
pub mod windows_audio;
pub mod windows_input;
#[cfg(any(windows, test))]
pub mod windows_service;

#[cfg(target_os = "macos")]
pub mod mac;
#[cfg(windows)]
pub mod win;
