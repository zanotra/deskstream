//! A client's process ending its session in each way it can, network and all. A host that does not
//! hear of it stays taken until the idle timeout.

// Helpers here unwrap too: a panic in a test is its failure report.
#![allow(clippy::unwrap_used)]

mod host;

use anyhow::Result;
use deskstream_client::decoding::Decoding;
use deskstream_client::session::{self, Gpu};
use deskstream_proto::control::VideoFormat;

use host::Fixture;

/// Offers HEVC, on a GPU without a device.
struct Decodes;

impl Gpu for Decodes {
    type Device = ();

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
}

#[test]
fn the_host_hears_a_session_the_window_closed() {
    let fixture = Fixture::new();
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
    let fixture = Fixture::new();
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

        fn identity() -> Result<String> {
            Decodes::identity()
        }

        fn device() -> Result<()> {
            anyhow::bail!("the GPU went away")
        }

        fn measure((): &(), gpu: String, screen: (u32, u32)) -> Result<Decoding> {
            Decodes::measure(&(), gpu, screen)
        }
    }

    let fixture = Fixture::new();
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
