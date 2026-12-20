//! The device's sound on the output chosen in Settings, or the PC's default, through WASAPI. It
//! opens again when Windows switches the default it follows, or the chosen output goes away or
//! comes back. The playout carries over, so its numbers cover the whole session.

use std::sync::Arc;

use anyhow::{Context, Result};
use deskstream_audio::{DevicePlayout, Failed};

use super::wasapi;
use crate::settings::{AudioDevice, DeviceList};

/// Whether Windows has a device to play sound on, so a session asks for sound only then.
pub fn has_output() -> bool {
    wasapi::has_default(::wasapi::Direction::Render)
}

/// Starts probing the output device `which`, unless its verdict is known, so the session's
/// stream need not once connected.
pub fn prepare(verdicts: &wasapi::Verdicts, which: &AudioDevice) {
    verdicts.warm(::wasapi::Direction::Render, which.clone());
}

/// The outputs to choose from, by id and name.
pub fn outputs() -> Result<DeviceList> {
    wasapi::devices(::wasapi::Direction::Render)
}

pub fn opener(
    which: AudioDevice,
    verdicts: wasapi::Verdicts,
) -> impl Fn(Arc<DevicePlayout>, Failed) -> Result<wasapi::Stream> {
    move |playout, failed| {
        wasapi::render(playout, which.clone(), verdicts.clone(), failed, "sound")
            .context("could not play on the output device")
    }
}
