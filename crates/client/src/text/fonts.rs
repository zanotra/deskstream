use std::io;
use std::sync::OnceLock;

use swash::{FontRef, NormalizedCoord};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Face {
    Regular,
    Medium,
    SemiBold,
    Mono,
    MonoSemiBold,
}

pub(super) struct Font {
    pub face: FontRef<'static>,
    pub coords: Box<[NormalizedCoord]>,
}

impl Face {
    pub(super) fn pixels(self, size: f32) -> f32 {
        // Segoe's lowercase and Consolas's figures look smaller at the same em size.
        if cfg!(windows) {
            size * match self {
                Self::Mono | Self::MonoSemiBold => 1.10,
                _ => 1.06,
            }
        } else {
            size
        }
    }

    pub(super) fn font(self) -> &'static Font {
        self.load()
            .expect("system font unavailable for text rendering")
    }

    fn load(self) -> Option<&'static Font> {
        // Stable keys let swash reuse its shape and scale caches between draws.
        static FONTS: [OnceLock<Option<Font>>; 5] = [const { OnceLock::new() }; 5];
        FONTS[self as usize]
            .get_or_init(|| {
                let face = platform::select(self)?;
                let weight = match self {
                    Self::Regular | Self::Mono => 400.,
                    Self::Medium => 500.,
                    Self::SemiBold | Self::MonoSemiBold => 600.,
                };
                // Keep optical sizing in text mode even when a high DPI screen doubles the pixels.
                let coords = face
                    .variations()
                    .normalized_coords([("wght", weight), ("opsz", 14.)])
                    .collect();
                Some(Font { face, coords })
            })
            .as_ref()
    }
}

/// Check before entering native drawing callbacks. Every other face can use the UI font.
pub fn check_system_fonts() -> io::Result<()> {
    if Face::Regular.load().is_none() {
        return Err(io::Error::new(io::ErrorKind::NotFound, platform::MISSING));
    }
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
type Data = memmap2::Mmap;
#[cfg(not(any(windows, target_os = "macos")))]
type Data = Vec<u8>;

struct Source {
    name: &'static str,
    data: OnceLock<Option<Data>>,
}

impl Source {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            data: OnceLock::new(),
        }
    }

    fn get(&'static self) -> Option<FontRef<'static>> {
        let data = self.data.get_or_init(|| match platform::open(self.name) {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                tracing::warn!(font = self.name, %error, "cannot open system font");
                None
            }
        });
        let font = FontRef::from_index(data.as_ref()?, 0);
        if font.is_none() {
            tracing::warn!(font = self.name, "invalid system font");
        }
        font
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

    pub fn open(name: &str) -> io::Result<Data> {
        let mut buf = [0u16; 260];
        let len = unsafe { GetSystemWindowsDirectoryW(Some(&mut buf)) } as usize;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len >= buf.len() {
            return Err(io::Error::other("Windows directory path too long"));
        }
        let root = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
        // Allow reads and replacement, but no writes to the mapped file.
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_DELETE: u32 = 4;
        let file = std::fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(root.join("Fonts").join(name))?;
        // SAFETY: these are OS-managed fonts and the mapping denies in-place writes.
        unsafe { Data::map(&file) }
    }

    pub const MISSING: &str = "Could not load Segoe UI or Arial from Windows Fonts.";

    pub fn select(face: Face) -> Option<FontRef<'static>> {
        static UI: Source = Source::new("SegUIVar.ttf");
        static REGULAR: Source = Source::new("segoeui.ttf");
        static SEMIBOLD: Source = Source::new("seguisb.ttf");
        static MONO: Source = Source::new("consola.ttf");
        static BOLD: Source = Source::new("consolab.ttf");
        static ARIAL: Source = Source::new("arial.ttf");
        match face {
            Face::MonoSemiBold => BOLD.get().or_else(|| MONO.get()),
            Face::Mono => MONO.get(),
            Face::SemiBold => UI.get().or_else(|| SEMIBOLD.get()),
            _ => None,
        }
        .or_else(|| UI.get())
        .or_else(|| REGULAR.get())
        .or_else(|| ARIAL.get())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    pub fn open(name: &str) -> io::Result<Data> {
        let file = std::fs::File::open(std::path::Path::new("/System/Library/Fonts").join(name))?;
        // SAFETY: the sealed system volume is read-only. Map SF once across all weights.
        unsafe { Data::map(&file) }
    }

    pub const MISSING: &str =
        "Could not load San Francisco or Helvetica from the system fonts folder.";

    pub fn select(face: Face) -> Option<FontRef<'static>> {
        static UI: Source = Source::new("SFNS.ttf");
        static MONO: Source = Source::new("SFNSMono.ttf");
        static MENLO: Source = Source::new("Menlo.ttc");
        static HELVETICA: Source = Source::new("Helvetica.ttc");
        match face {
            Face::Mono | Face::MonoSemiBold => MONO.get().or_else(|| MENLO.get()),
            _ => None,
        }
        .or_else(|| UI.get())
        .or_else(|| HELVETICA.get())
    }
}

// Linux renders headless snapshots and exercises the same layout code in tests.
#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use super::*;

    pub fn open(name: &str) -> io::Result<Data> {
        std::fs::read(std::path::Path::new("/usr/share/fonts/truetype").join(name))
    }

    pub const MISSING: &str = "install fonts-dejavu-core for UI snapshots";

    pub fn select(face: Face) -> Option<FontRef<'static>> {
        static UI: Source = Source::new("dejavu/DejaVuSans.ttf");
        static BOLD: Source = Source::new("dejavu/DejaVuSans-Bold.ttf");
        static MONO: Source = Source::new("dejavu/DejaVuSansMono.ttf");
        static MONO_BOLD: Source = Source::new("dejavu/DejaVuSansMono-Bold.ttf");
        static LIBERATION: Source = Source::new("liberation2/LiberationSans-Regular.ttf");
        match face {
            Face::Mono => MONO.get(),
            Face::MonoSemiBold => MONO_BOLD.get().or_else(|| MONO.get()),
            Face::SemiBold => BOLD.get(),
            _ => None,
        }
        .or_else(|| UI.get())
        .or_else(|| LIBERATION.get())
    }
}
