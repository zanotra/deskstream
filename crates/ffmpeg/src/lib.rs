//! FFmpeg for deskstream on Windows: the HEVC and H.264 decoders on D3D11VA the client uses and
//! the NVENC encoders the host uses. Prefers DLLs placed beside the executable (so users can
//! replace the LGPL libraries), falling back to DLLs bundled into the binary and extracted once to
//! the user's local cache directory. Its messages go to the app's log.

#[cfg(any(windows, test))]
mod bundle;

#[cfg(windows)]
#[allow(unsafe_op_in_unsafe_fn, clippy::missing_safety_doc)]
mod sys {
    pub mod avcodec;
    pub mod avutil;
    pub mod types;
}

#[cfg(windows)]
mod win {
    use std::ffi::{CStr, c_char, c_int, c_void};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    use anyhow::{Context, Result, anyhow, bail};
    use libloading::os::windows::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, Library,
    };

    use crate::bundle::{self, AVCODEC_DLL, AVUTIL_DLL};
    use crate::sys;
    use crate::sys::types::*;

    #[cfg(bundled_ffmpeg)]
    const fn bundle_number(value: &str) -> u32 {
        match u32::from_str_radix(value, 10) {
            Ok(number) => number,
            Err(_) => panic!("invalid generated FFmpeg metadata"),
        }
    }

    #[cfg(bundled_ffmpeg)]
    macro_rules! payload {
        ($key:literal) => {
            bundle::Payload {
                compressed: include_bytes!(env!(concat!("DESKSTREAM_BUNDLED_", $key, "_PATH"))),
                size: bundle_number(env!(concat!("DESKSTREAM_BUNDLED_", $key, "_SIZE"))) as usize,
                crc: bundle_number(env!(concat!("DESKSTREAM_BUNDLED_", $key, "_CRC"))),
            }
        };
    }

    #[cfg(bundled_ffmpeg)]
    const BUNDLED: bundle::BundledFiles = bundle::BundledFiles {
        hash: env!("DESKSTREAM_BUNDLED_FFMPEG_HASH"),
        avutil: payload!("AVUTIL"),
        avcodec: payload!("AVCODEC"),
        ffmpeg_license: payload!("FFMPEG_LICENSE"),
        nv_license: payload!("NV_LICENSE"),
    };

    pub struct Ffmpeg {
        pub avcodec: sys::avcodec::Avcodec,
        pub avutil: sys::avutil::Avutil,
    }

    static LOADED: OnceLock<std::result::Result<Ffmpeg, String>> = OnceLock::new();

    /// FFmpeg, loaded on first use.
    pub fn ffmpeg() -> Result<&'static Ffmpeg> {
        LOADED
            .get_or_init(|| load().map_err(|error| format!("{error:#}")))
            .as_ref()
            .map_err(|error| anyhow!("{error}"))
    }

    fn load() -> Result<Ffmpeg> {
        let exe_dir = std::env::current_exe()
            .context("could not find the executable's folder")?
            .parent()
            .map(Path::to_path_buf)
            .context("the executable has no folder")?;

        #[cfg(bundled_ffmpeg)]
        let bundled = Some(&BUNDLED);
        #[cfg(not(bundled_ffmpeg))]
        let bundled = None;

        let folder = bundle::resolve_dll_dir(&exe_dir, bundled)?;
        tracing::debug!(dir = %folder.display(), "loading FFmpeg DLLs");

        // Only from the chosen folder and System32, never the working directory or PATH, which
        // could hold someone else's DLL of the same name.
        let open = |name: &str| -> Result<Library> {
            let path: PathBuf = folder.join(name);
            // SAFETY: loading runs the DLL's initialization, which for FFmpeg only sets up tables.
            unsafe {
                Library::load_with_flags(
                    &path,
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            }
            .with_context(|| format!("could not load {}", path.display()))
        };
        let avutil = open(AVUTIL_DLL)?;
        let avcodec = open(AVCODEC_DLL)?;
        // SAFETY: every function in the tables is looked up by its C name, with the signature
        // bindgen read from the same FFmpeg's headers.
        let ffmpeg = unsafe {
            Ffmpeg {
                avutil: sys::avutil::Avutil::from_library(avutil)
                    .with_context(|| format!("{AVUTIL_DLL} lacks a function deskstream needs"))?,
                avcodec: sys::avcodec::Avcodec::from_library(avcodec)
                    .with_context(|| format!("{AVCODEC_DLL} lacks a function deskstream needs"))?,
            }
        };
        // SAFETY: plain calls into the loaded DLLs.
        let (avcodec, avutil) = unsafe {
            (
                (ffmpeg.avcodec.avcodec_version)() >> 16,
                (ffmpeg.avutil.avutil_version)() >> 16,
            )
        };
        if avcodec != LIBAVCODEC_VERSION_MAJOR || avutil != LIBAVUTIL_VERSION_MAJOR {
            bail!(
                "{AVCODEC_DLL} is avcodec {avcodec} and {AVUTIL_DLL} avutil {avutil}, \
                 not the {LIBAVCODEC_VERSION_MAJOR} and {LIBAVUTIL_VERSION_MAJOR} deskstream was built for"
            );
        }
        // SAFETY: the callback is a plain function that outlives the process's use of FFmpeg.
        unsafe {
            (ffmpeg.avutil.av_log_set_level)(AV_LOG_WARNING as c_int);
            (ffmpeg.avutil.av_log_set_callback)(Some(log));
        }
        Ok(ffmpeg)
    }

    /// Sends FFmpeg's messages to the app's log.
    unsafe extern "C" fn log(
        object: *mut c_void,
        level: c_int,
        format: *const c_char,
        args: va_list,
    ) {
        // Never loads: the callback is set only once loading has succeeded.
        let Some(Ok(ffmpeg)) = LOADED.get() else {
            return;
        };
        if level > AV_LOG_WARNING as c_int {
            return;
        }
        let mut line = [0 as c_char; 1024];
        let mut prefix: c_int = 1;
        // SAFETY: FFmpeg hands over its own format and arguments, and the line buffer's size is
        // given; FFmpeg ends the line with a NUL within it.
        let text = unsafe {
            (ffmpeg.avutil.av_log_format_line2)(
                object,
                level,
                format,
                args,
                line.as_mut_ptr(),
                line.len() as c_int,
                &mut prefix,
            );
            CStr::from_ptr(line.as_ptr()).to_string_lossy()
        };
        let text = text.trim_end();
        if level <= AV_LOG_ERROR as c_int {
            tracing::warn!(target: "ffmpeg", "{text}");
        } else {
            tracing::debug!(target: "ffmpeg", "{text}");
        }
    }

    /// FFmpeg's text for an error code.
    pub fn error_text(code: c_int) -> String {
        let Ok(ffmpeg) = ffmpeg() else {
            return format!("FFmpeg error {code}");
        };
        let mut text = [0 as c_char; AV_ERROR_MAX_STRING_SIZE as usize];
        // SAFETY: the buffer's size is given and av_strerror always ends it with a NUL.
        unsafe {
            (ffmpeg.avutil.av_strerror)(code, text.as_mut_ptr(), text.len());
            CStr::from_ptr(text.as_ptr()).to_string_lossy().into_owned()
        }
    }

    /// `AVERROR(EAGAIN)`: send or receive again after the other.
    pub const AGAIN: c_int = -EAGAIN;
    /// `AVERROR_EOF`, FFmpeg's tag `"EOF "` negated.
    pub const END_OF_FILE: c_int = -(i32::from_le_bytes(*b"EOF "));
}

#[cfg(windows)]
pub use sys::types::*;
#[cfg(windows)]
pub use win::{AGAIN, END_OF_FILE, Ffmpeg, error_text, ffmpeg};
