//! `if-watch` hears only of interfaces here, and so misses an address that DHCP changes on one
//! that stays up.

use std::collections::HashSet;
use std::ffi::c_void;
use std::io::Result;
use std::net::IpAddr;

use tokio::sync::Notify;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::IpHelper::{
    MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW, NotifyUnicastIpAddressChange,
};
use windows::Win32::Networking::WinSock::AF_UNSPEC;

/// Static, so a callback always finds it.
static CHANGE: Notify = Notify::const_new();

unsafe extern "system" fn on_change(
    _: *const c_void,
    _: *const MIB_UNICASTIPADDRESS_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    CHANGE.notify_one();
}

pub struct Addresses;

impl Addresses {
    /// Subscribes until the process ends, as the launcher follows its addresses until it quits.
    pub fn new() -> Result<Self> {
        let mut subscription = HANDLE::default();
        // SAFETY: the callback reads none of its arguments.
        unsafe {
            NotifyUnicastIpAddressChange(AF_UNSPEC, Some(on_change), None, 0, &mut subscription)
        }
        .ok()?;
        Ok(Self)
    }

    pub async fn changed(&mut self) -> Result<()> {
        CHANGE.notified().await;
        Ok(())
    }

    pub fn current(&self) -> Result<HashSet<IpAddr>> {
        let interfaces = if_addrs::get_if_addrs()?;
        Ok(interfaces.iter().map(|interface| interface.ip()).collect())
    }
}
