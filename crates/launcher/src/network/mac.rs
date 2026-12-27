use std::collections::HashSet;
use std::future::poll_fn;
use std::io::Result;
use std::net::IpAddr;

use if_watch::tokio::IfWatcher;

pub struct Addresses(IfWatcher);

impl Addresses {
    pub fn new() -> Result<Self> {
        IfWatcher::new().map(Self)
    }

    pub async fn changed(&mut self) -> Result<()> {
        poll_fn(|cx| self.0.poll_if_event(cx)).await.map(|_| ())
    }

    pub fn current(&self) -> Result<HashSet<IpAddr>> {
        Ok(self.0.iter().map(|net| net.addr()).collect())
    }
}
