//! The D3D11 device decoding and presentation share.

use anyhow::{Context, Result};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows_core::Interface;

pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

impl Device {
    /// A hardware device on the default adapter that can decode video.
    pub fn new() -> Result<Self> {
        let mut device = None;
        let mut context = None;
        // SAFETY: the out pointers live across the call and the feature level slice is valid.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .context("could not create a hardware D3D11 device with video support")?;
        let device = device.context("D3D11 returned no device")?;
        let context = context.context("D3D11 returned no immediate context")?;
        // Media Foundation's decoder uses the immediate context from its own threads.
        let multithread: ID3D11Multithread = device
            .cast()
            .context("the D3D11 device has no multithread protection")?;
        // SAFETY: plain COM call on a live interface. It returns the previous setting, not a
        // status.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        Ok(Self { device, context })
    }
}
