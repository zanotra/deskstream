//! Following this computer's own addresses, which change as it switches between adapters, joins
//! another network or connects a VPN.

#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod win;

use std::time::Duration;

#[cfg(target_os = "macos")]
use mac::Addresses;
#[cfg(windows)]
use win::Addresses;

/// How long the addresses must stay put before they count. An adapter loses and gains several in
/// a row as it comes up, and the last one is what connects.
const SETTLE: Duration = Duration::from_millis(500);

/// Calls `changed` each time this computer's addresses settle on others, until dropped. Ends early
/// when the system stops saying, which only leaves devices to be found by the usual retries.
pub async fn follow(changed: impl Fn()) {
    if let Err(error) = watch(changed).await {
        tracing::warn!("could not follow this computer's network addresses: {error}");
    }
}

async fn watch(changed: impl Fn()) -> std::io::Result<()> {
    let mut addresses = Addresses::new()?;
    // A Mac first reports the addresses there already are.
    settle(&mut addresses).await?;
    let mut last = addresses.current()?;
    loop {
        addresses.changed().await?;
        settle(&mut addresses).await?;
        let now = addresses.current()?;
        if now != last {
            tracing::info!("this computer's network addresses changed");
            last = now;
            changed();
        }
    }
}

async fn settle(addresses: &mut Addresses) -> std::io::Result<()> {
    while let Ok(change) = tokio::time::timeout(SETTLE, addresses.changed()).await {
        change?;
    }
    Ok(())
}
