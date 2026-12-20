//! Virtual display processes, CoreGraphics queries and the host's saved display list.

use std::path::{Path, PathBuf};

use deskstream_net::store;
use deskstream_proto::control::{DisplayId, VirtualMode};
use tracing::warn;

use super::display;
use super::made::{self, MadeDisplay};
use crate::made_displays::{Adapter, Display, HeldDisplay, Lost, MadeDisplays, Saved};

struct MacDisplays {
    path: PathBuf,
}

impl MadeDisplays {
    pub fn load(data: &Path) -> Self {
        let path = data.join("made-displays.json");
        let saved = store::load(&path).unwrap_or_else(|error| {
            warn!(%error, "not keeping the displays made before");
            Saved::default()
        });
        Self::new(MacDisplays { path }, made::available(), saved)
    }
}

impl Adapter for MacDisplays {
    fn make(
        &self,
        mode: VirtualMode,
        serial: u32,
        name: String,
        lost: Lost,
    ) -> Result<Box<dyn HeldDisplay>, String> {
        Ok(Box::new(MadeDisplay::new(mode, serial, name, lost)?))
    }

    fn is_main(&self, id: u32) -> bool {
        display::is_main(id)
    }

    fn is_made(&self, id: u32) -> bool {
        made::is_made(id)
    }

    fn is_made_with(&self, id: u32, serial: u32) -> bool {
        made::is_made_with(id, serial)
    }

    fn find(&self, id: DisplayId) -> Result<Display, String> {
        display::find(Some(id))
    }

    fn save(&self, saved: &Saved) -> Result<(), String> {
        store::save(&self.path, saved).map_err(|error| error.to_string())
    }
}

impl HeldDisplay for MadeDisplay {
    fn display(&self) -> Display {
        self.display()
    }

    fn mode(&self) -> VirtualMode {
        self.mode
    }

    fn serial(&self) -> u32 {
        self.serial
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn is_gone(&self) -> bool {
        self.is_gone()
    }
}
