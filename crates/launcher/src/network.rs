//! Following this computer's own addresses, which change as it switches between adapters, joins
//! another network or connects a VPN.

use std::collections::HashSet;
use std::future::poll_fn;
use std::time::Duration;

use if_watch::IpNet;
use if_watch::tokio::IfWatcher;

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
    let mut watcher = IfWatcher::new()?;
    // The watcher first reports the addresses there already are.
    settle(&mut watcher).await?;
    let mut last = addresses(&watcher);
    loop {
        next(&mut watcher).await?;
        settle(&mut watcher).await?;
        let now = addresses(&watcher);
        if now != last {
            tracing::info!("this computer's network addresses changed");
            last = now;
            changed();
        }
    }
}

async fn next(watcher: &mut IfWatcher) -> std::io::Result<()> {
    poll_fn(|cx| watcher.poll_if_event(cx)).await.map(|_| ())
}

async fn settle(watcher: &mut IfWatcher) -> std::io::Result<()> {
    while let Ok(event) = tokio::time::timeout(SETTLE, next(watcher)).await {
        event?;
    }
    Ok(())
}

fn addresses(watcher: &IfWatcher) -> HashSet<IpNet> {
    watcher.iter().copied().collect()
}
