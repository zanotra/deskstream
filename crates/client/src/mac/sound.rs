//! The host's sound on the output chosen in Settings, or this Mac's default, through Core Audio
//! via cpal. Core Audio reroutes a stream on the default output when the default changes; when a
//! device goes away or fails to open, [`deskstream_audio::KeepOpen`] opens it again.

use std::sync::Arc;

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use deskstream_audio::{DevicePlayout, Failed};
use tracing::info;

use crate::settings::{AudioDevice, DeviceList};

/// Whether macOS has a device to play sound on, so a session asks for sound only then.
pub fn has_output() -> bool {
    cpal::default_host().default_output_device().is_some()
}

/// The outputs to choose from, by id and name.
pub fn outputs() -> Result<DeviceList> {
    let devices = cpal::default_host()
        .output_devices()
        .context("could not list macOS sound outputs")?;
    let mut list: DeviceList = devices
        .filter_map(|device| {
            let id = device.id().ok()?.to_string();
            let name = device.description().ok()?.name().to_owned();
            Some((id, name))
        })
        .collect();
    list.sort_by_cached_key(|(_, name)| name.to_lowercase());
    Ok(list)
}

pub fn opener(which: AudioDevice) -> impl Fn(Arc<DevicePlayout>, Failed) -> Result<cpal::Stream> {
    move |playout, failed| {
        let device = output_device(&which)?;
        playout
            .play_on(&device, failed, "sound")
            .context("could not play on the output device")
    }
}

/// The output device chosen in Settings when it is plugged in, or the Mac's default.
fn output_device(which: &AudioDevice) -> Result<cpal::Device> {
    let host = cpal::default_host();
    if let AudioDevice::Chosen { id, name } = which {
        if let Some(device) = id
            .parse::<cpal::DeviceId>()
            .ok()
            .and_then(|id| host.device_by_id(&id))
            .filter(DeviceTrait::supports_output)
        {
            return Ok(device);
        }
        info!(device = %name, "the chosen device is not there; using the default");
    }
    host.default_output_device()
        .context("macOS has no sound output device")
}
