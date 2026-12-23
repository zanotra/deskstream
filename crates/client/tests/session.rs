//! A client's process opening a session and ending it in each way it can, network and all. A host
//! that does not hear of the end stays taken until the idle timeout.

// Helpers here unwrap too: a panic in a test is its failure report.
#![allow(clippy::unwrap_used)]

mod host;

use std::sync::{Condvar, Mutex};
use std::time::Duration;

use anyhow::Result;
use deskstream_client::decoding::Decoding;
use deskstream_client::session::{self, Gpu};
use deskstream_proto::control::VideoFormat;

use host::Fixture;

/// How long a step on one side may wait for the other.
const WAIT: Duration = Duration::from_secs(10);

/// Something one thread waits for another to reach.
struct Gate {
    reached: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    const fn new() -> Self {
        Self {
            reached: Mutex::new(false),
            changed: Condvar::new(),
        }
    }

    fn reach(&self) {
        *self.reached.lock().unwrap() = true;
        self.changed.notify_all();
    }

    /// Whether it was reached in time.
    fn wait(&self) -> bool {
        let reached = self.reached.lock().unwrap();
        *self
            .changed
            .wait_timeout_while(reached, WAIT, |reached| !*reached)
            .unwrap()
            .0
    }
}

/// Offers HEVC, on a GPU without a device.
struct Decodes;

impl Gpu for Decodes {
    type Device = ();
    type Drawing = ();

    fn identity() -> Result<String> {
        Ok("gpu".into())
    }

    fn device() -> Result<()> {
        Ok(())
    }

    fn measure((): &(), gpu: String, screen: (u32, u32)) -> Result<Decoding> {
        Ok(Decoding {
            gpu,
            screen,
            formats: vec![(VideoFormat::HevcMain, None)],
        })
    }

    fn drawing((): ()) -> Result<()> {
        Ok(())
    }
}

/// Decodes, but cannot draw, as when the shaders do not compile.
struct Undrawable;

impl Gpu for Undrawable {
    type Device = ();
    type Drawing = ();

    fn identity() -> Result<String> {
        Decodes::identity()
    }

    fn device() -> Result<()> {
        Ok(())
    }

    fn measure((): &(), gpu: String, screen: (u32, u32)) -> Result<Decoding> {
        Decodes::measure(&(), gpu, screen)
    }

    fn drawing((): ()) -> Result<()> {
        anyhow::bail!("the shaders did not compile")
    }
}

#[test]
fn the_host_hears_a_session_the_window_closed() {
    let fixture = Fixture::new(|| Ok(()));
    session::run(|network| {
        let opened = fixture.open::<Decodes>(network)?;
        fixture.started();
        opened.session.close();
        Ok(())
    })
    .unwrap();
    fixture.ended();
}

#[test]
fn the_host_hears_a_session_whose_window_never_opened() {
    let fixture = Fixture::new(|| Ok(()));
    let ended: Result<()> = session::run(|network| {
        let _opened = fixture.open::<Decodes>(network)?;
        fixture.started();
        anyhow::bail!("could not start the render thread")
    });
    assert!(ended.is_err());
    fixture.ended();
}

#[test]
fn the_host_hears_an_opening_that_failed_once_it_accepted() {
    /// Has no device after all, which shows once the host accepted what was measured last time.
    struct Broken;

    impl Gpu for Broken {
        type Device = ();
        type Drawing = ();

        fn identity() -> Result<String> {
            Decodes::identity()
        }

        fn device() -> Result<()> {
            anyhow::bail!("the GPU went away")
        }

        fn measure((): &(), gpu: String, screen: (u32, u32)) -> Result<Decoding> {
            Decodes::measure(&(), gpu, screen)
        }

        fn drawing((): ()) -> Result<()> {
            Ok(())
        }
    }

    let fixture = Fixture::new(|| Ok(()));
    session::run(|network| fixture.open::<Decodes>(network).map(drop)).unwrap();
    fixture.ended();
    let ended = session::run(|network| {
        let opened = fixture.open::<Broken>(network).map(drop);
        fixture.started();
        opened
    });
    assert_eq!(ended.unwrap_err().to_string(), "the GPU went away");
    fixture.ended();
}

#[test]
fn what_draws_is_made_after_the_hello_and_before_the_host_accepts() {
    static ASKED: Gate = Gate::new();
    static MADE: Gate = Gate::new();

    struct Waiting;
    impl Gpu for Waiting {
        type Device = ();
        type Drawing = &'static str;

        fn identity() -> Result<String> {
            Decodes::identity()
        }

        fn device() -> Result<()> {
            Ok(())
        }

        fn measure((): &(), gpu: String, screen: (u32, u32)) -> Result<Decoding> {
            Decodes::measure(&(), gpu, screen)
        }

        fn drawing((): ()) -> Result<&'static str> {
            anyhow::ensure!(ASKED.wait(), "a first session's hello waited for this");
            MADE.reach();
            Ok("made")
        }
    }

    let fixture = Fixture::new(|| {
        ASKED.reach();
        if MADE.wait() {
            Ok(())
        } else {
            Err("making what draws waited for the host to accept".into())
        }
    });
    let drawing = session::run(|network| Ok(fixture.open::<Waiting>(network)?.drawing));
    assert_eq!(drawing.unwrap(), "made");
}

#[test]
fn shaders_that_do_not_compile_end_the_session_and_say_why() {
    let fixture = Fixture::new(|| Ok(()));
    let ended = session::run(|network| {
        let opened = fixture.open::<Undrawable>(network).map(drop);
        fixture.started();
        opened
    });
    assert_eq!(
        ended.unwrap_err().to_string(),
        "the shaders did not compile"
    );
    fixture.ended();
}

#[test]
fn a_refusal_is_told_even_when_the_shaders_fail_too() {
    let fixture = Fixture::new(|| Err("the screen is locked".into()));
    let ended = session::run(|network| fixture.open::<Undrawable>(network).map(drop));
    let error = format!("{:#}", ended.unwrap_err());
    assert!(error.contains("the screen is locked"), "{error}");
    assert!(!error.contains("shaders"), "{error}");
}
