//! Session 0 runs one worker at a time in the active physical console session.

use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{info, warn};

// Poll in case a console change notification is missed.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(15);
const HEALTHY_UPTIME: Duration = Duration::from_secs(30);

pub(crate) trait Platform {
    type Worker;

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn stopping(&self) -> bool;
    fn active_session(&self) -> Option<u32>;
    fn spawn(&mut self, session: u32) -> Result<Self::Worker>;
    fn stop_gracefully(&mut self, worker: Self::Worker);

    /// Block until a service notification, worker exit or timeout. More than one can be ready.
    fn wait(&mut self, worker: Option<&Self::Worker>, timeout: Duration) -> Result<()>;
    fn exited(&self, worker: &Self::Worker) -> Result<bool>;
}

pub(crate) fn run(os: &mut impl Platform) -> Result<()> {
    while !os.stopping() {
        match os.active_session() {
            Some(session) => supervise_session(os, session)?,
            None => os.wait(None, POLL_INTERVAL)?,
        }
    }
    Ok(())
}

fn supervise_session(os: &mut impl Platform, session: u32) -> Result<()> {
    let _span = tracing::info_span!("console", session).entered();
    let mut delay = INITIAL_BACKOFF;
    let mut retry_at = os.now();
    while !os.stopping() && os.active_session() == Some(session) {
        let remaining = retry_at.saturating_duration_since(os.now());
        if !remaining.is_zero() {
            os.wait(None, remaining.min(POLL_INTERVAL))?;
            continue;
        }

        match os.spawn(session) {
            Ok(worker) => {
                let started = os.now();
                info!(session, "started active-session SYSTEM worker");
                let exited = watch_worker(os, session, &worker);
                if !matches!(exited, Ok(true)) {
                    info!(session, "stopping active-session worker");
                    os.stop_gracefully(worker);
                    return exited.map(|_| ());
                }
                if os.now().duration_since(started) >= HEALTHY_UPTIME {
                    delay = INITIAL_BACKOFF;
                }
            }
            Err(error) => warn!(session, "could not start worker: {error:#}"),
        }
        retry_at = os.now() + delay;
        delay = (delay * 2).min(MAX_BACKOFF);
    }
    Ok(())
}

fn watch_worker<P: Platform>(os: &mut P, session: u32, worker: &P::Worker) -> Result<bool> {
    while !os.stopping() && os.active_session() == Some(session) {
        os.wait(Some(worker), POLL_INTERVAL)?;
        // A service wake can win the wait even when the worker exited at the same instant.
        if os.exited(worker)? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::VecDeque;

    use anyhow::bail;

    use super::*;
    use Action::*;
    use Event::*;

    enum Event {
        Session(Option<u32>),
        Exit,
        WakeAndExit(u32),
        Shutdown,
        WaitFailed,
    }

    #[derive(Debug, PartialEq)]
    enum Action {
        Spawn(u32),
        Stop(u32),
    }

    struct Worker {
        session: u32,
        exited: Cell<bool>,
    }

    struct Fake {
        start: Instant,
        elapsed: Duration,
        session: Option<u32>,
        stopping: bool,
        spawn_failures: usize,
        events: VecDeque<(u64, Event)>,
        actions: Vec<(u64, Action)>,
    }

    impl Fake {
        fn new(events: impl IntoIterator<Item = (u64, Event)>) -> Self {
            Self {
                start: Instant::now(),
                elapsed: Duration::ZERO,
                session: Some(1),
                stopping: false,
                spawn_failures: 0,
                events: events.into_iter().collect(),
                actions: Vec::new(),
            }
        }
    }

    impl Platform for Fake {
        type Worker = Worker;

        fn now(&self) -> Instant {
            self.start + self.elapsed
        }

        fn stopping(&self) -> bool {
            self.stopping
        }

        fn active_session(&self) -> Option<u32> {
            self.session
        }

        fn spawn(&mut self, session: u32) -> Result<Worker> {
            self.actions.push((self.elapsed.as_secs(), Spawn(session)));
            if self.spawn_failures > 0 {
                self.spawn_failures -= 1;
                bail!("spawn failed");
            }
            Ok(Worker {
                session,
                exited: Cell::new(false),
            })
        }

        fn stop_gracefully(&mut self, worker: Worker) {
            assert!(!worker.exited.get(), "stopping an exited worker");
            self.actions
                .push((self.elapsed.as_secs(), Stop(worker.session)));
        }

        fn wait(&mut self, worker: Option<&Worker>, timeout: Duration) -> Result<()> {
            assert!(!timeout.is_zero() && timeout <= POLL_INTERVAL);
            assert!(
                !worker.is_some_and(|w| w.exited.get()),
                "missed worker exit"
            );
            let at = Duration::from_secs(self.events.front().expect("missing shutdown").0);
            if self.elapsed + timeout < at {
                self.elapsed += timeout;
                return Ok(());
            }
            self.elapsed = at;
            match self.events.pop_front().unwrap().1 {
                Session(id) => self.session = id,
                Exit => worker.unwrap().exited.set(true),
                WakeAndExit(id) => {
                    self.session = Some(id);
                    worker.unwrap().exited.set(true);
                }
                Shutdown => self.stopping = true,
                WaitFailed => bail!("wait failed"),
            }
            Ok(())
        }

        fn exited(&self, worker: &Worker) -> Result<bool> {
            Ok(worker.exited.get())
        }
    }

    #[test]
    fn simultaneous_wake_and_exit_reaps_before_retry_or_session_switch() {
        let mut os = Fake::new([(1, WakeAndExit(1)), (3, WakeAndExit(2)), (4, Shutdown)]);
        run(&mut os).unwrap();
        assert_eq!(
            os.actions,
            [(0, Spawn(1)), (2, Spawn(1)), (3, Spawn(2)), (4, Stop(2))]
        );
    }

    #[test]
    fn switches_and_disconnects_stop_the_old_worker_before_spawning() {
        let mut os = Fake::new([
            (1, Session(Some(2))),
            (2, Session(None)),
            (7, Session(Some(3))),
            (8, Shutdown),
        ]);
        run(&mut os).unwrap();
        assert_eq!(
            os.actions,
            [
                (0, Spawn(1)),
                (1, Stop(1)),
                (1, Spawn(2)),
                (2, Stop(2)),
                (7, Spawn(3)),
                (8, Stop(3))
            ]
        );
    }

    #[test]
    fn restart_delay_doubles_across_failures_caps_and_resets_after_healthy_uptime() {
        let mut os = Fake::new([
            (2, Exit),
            (5, Exit),
            (10, Exit),
            (19, Exit),
            (64, Exit),
            (66, Shutdown),
        ]);
        os.spawn_failures = 1;
        run(&mut os).unwrap();
        assert_eq!(
            os.actions,
            [
                (0, Spawn(1)),
                (1, Spawn(1)),
                (4, Spawn(1)),
                (9, Spawn(1)),
                (18, Spawn(1)),
                (34, Spawn(1)),
                (65, Spawn(1)),
                (66, Stop(1))
            ]
        );
    }

    #[test]
    fn session_change_interrupts_backoff_and_shutdown_cancels_retry() {
        let mut os = Fake::new([(2, Session(Some(2))), (3, Shutdown)]);
        os.spawn_failures = 4;
        run(&mut os).unwrap();
        assert_eq!(os.actions, [(0, Spawn(1)), (1, Spawn(1)), (2, Spawn(2))]);
    }

    #[test]
    fn failed_wait_still_stops_the_worker_gracefully() {
        let mut os = Fake::new([(1, WaitFailed)]);
        assert_eq!(run(&mut os).unwrap_err().to_string(), "wait failed");
        assert_eq!(os.actions, [(0, Spawn(1)), (1, Stop(1))]);
    }
}
