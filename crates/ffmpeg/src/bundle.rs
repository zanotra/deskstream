use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use flate2::{Crc, read::ZlibDecoder};

/// The DLLs `tools/build-ffmpeg.sh` builds, named by the major versions the bindings were made
/// from: a DLL of another major version lays its structures out differently.
pub(crate) const AVCODEC_DLL: &str = "avcodec-63.dll";
pub(crate) const AVUTIL_DLL: &str = "avutil-61.dll";
pub(crate) const FFMPEG_LICENSE_FILE: &str = "FFmpeg-COPYING.LGPLv2.1.txt";
pub(crate) const NV_LICENSE_FILE: &str = "nv-codec-headers-LICENSE.txt";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
pub(crate) struct Payload {
    pub(crate) compressed: &'static [u8],
    pub(crate) size: usize,
    pub(crate) crc: u32,
}

impl Payload {
    fn matches(self, bytes: &[u8]) -> bool {
        let mut crc = Crc::new();
        crc.update(bytes);
        bytes.len() == self.size && crc.sum() == self.crc
    }

    fn cached(self, path: &Path) -> bool {
        // Check length before reading a potentially oversized, damaged cache entry.
        fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == self.size as u64)
            && fs::read(path).is_ok_and(|bytes| self.matches(&bytes))
    }
}

pub(crate) struct BundledFiles {
    pub(crate) hash: &'static str,
    pub(crate) avutil: Payload,
    pub(crate) avcodec: Payload,
    pub(crate) ffmpeg_license: Payload,
    pub(crate) nv_license: Payload,
}

/// Chooses where FFmpeg's DLLs should be loaded from.
///
/// Adjacent DLLs beside the executable always take precedence so a user can replace the LGPL
/// FFmpeg libraries without rebuilding. Otherwise, when DLLs were bundled into the binary, they
/// are extracted once into a content-hashed cache directory and loaded from there.
pub(crate) fn resolve_dll_dir(exe_dir: &Path, bundled: Option<&BundledFiles>) -> Result<PathBuf> {
    resolve_dll_dir_with(exe_dir, bundled, cache_dir)
}

fn resolve_dll_dir_with(
    exe_dir: &Path,
    bundled: Option<&BundledFiles>,
    make_cache_dir: impl FnOnce(&str) -> PathBuf,
) -> Result<PathBuf> {
    if has_adjacent_dlls(exe_dir) {
        return Ok(exe_dir.to_path_buf());
    }
    let Some(bundled) = bundled else {
        return Ok(exe_dir.to_path_buf());
    };
    let dir = make_cache_dir(bundled.hash);
    extract_all(&dir, bundled)?;
    Ok(dir)
}

pub(crate) fn has_adjacent_dlls(dir: &Path) -> bool {
    dir.join(AVCODEC_DLL).is_file() && dir.join(AVUTIL_DLL).is_file()
}

pub(crate) fn cache_dir(hash: &str) -> PathBuf {
    match directories::ProjectDirs::from("com", "zanotra", "deskstream") {
        Some(dirs) => dirs.cache_dir().join("ffmpeg").join(hash),
        None => std::env::temp_dir().join(format!("deskstream-ffmpeg-{hash}")),
    }
}

fn extract_all(dir: &Path, bundled: &BundledFiles) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| format!("could not create FFmpeg cache directory {}", dir.display()))?;
    for (name, payload) in [
        (AVUTIL_DLL, bundled.avutil),
        (AVCODEC_DLL, bundled.avcodec),
        (FFMPEG_LICENSE_FILE, bundled.ffmpeg_license),
        (NV_LICENSE_FILE, bundled.nv_license),
    ] {
        extract_file(dir, name, payload)?;
    }
    Ok(())
}

fn extract_file(dir: &Path, name: &str, payload: Payload) -> Result<()> {
    let target = dir.join(name);
    if payload.cached(&target) {
        return Ok(());
    }

    let mut bytes = Vec::with_capacity(payload.size);
    ZlibDecoder::new(payload.compressed)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not decompress bundled {name}"))?;
    anyhow::ensure!(payload.matches(&bytes), "invalid bundled {name}");

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!("{name}.{}.{seq}.tmp", std::process::id()));
    if let Err(err) = fs::write(&temp, bytes) {
        // Best-effort cleanup of the partial temp file before surfacing the write error.
        let _ = fs::remove_file(&temp);
        return Err(err).with_context(|| format!("could not write {}", temp.display()));
    }

    if let Err(err) = fs::rename(&temp, &target) {
        // Best-effort cleanup of our temp file if another process raced and won.
        let _ = fs::remove_file(&temp);
        if payload.cached(&target) {
            return Ok(());
        }
        return Err(err).with_context(|| {
            format!(
                "could not place bundled FFmpeg file at {}",
                target.display()
            )
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use flate2::{Compression, read::ZlibEncoder};
    use std::sync::LazyLock;

    fn payload(bytes: &[u8]) -> Payload {
        let mut compressed = Vec::new();
        ZlibEncoder::new(bytes, Compression::best())
            .read_to_end(&mut compressed)
            .unwrap();
        let mut crc = Crc::new();
        crc.update(bytes);
        Payload {
            compressed: compressed.leak(),
            size: bytes.len(),
            crc: crc.sum(),
        }
    }

    static SAMPLE: LazyLock<BundledFiles> = LazyLock::new(|| BundledFiles {
        hash: "0123456789abcdef",
        avutil: payload(b"fake-avutil-dll-bytes"),
        avcodec: payload(b"fake-avcodec-dll-bytes-longer"),
        ffmpeg_license: payload(b"LGPL v2.1 license text"),
        nv_license: payload(b"MIT license text"),
    });

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "deskstream-ffmpeg-test-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn adjacent_dlls_override_bundled() {
        let root = TempDir::new("adjacent");
        let exe_dir = root.path().join("exe");
        let cache_root = root.path().join("cache");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::write(exe_dir.join(AVCODEC_DLL), b"custom-avcodec").unwrap();
        fs::write(exe_dir.join(AVUTIL_DLL), b"custom-avutil").unwrap();

        let chosen =
            resolve_dll_dir_with(&exe_dir, Some(&SAMPLE), |hash| cache_root.join(hash)).unwrap();
        assert_eq!(chosen, exe_dir);
        assert!(!cache_root.exists());
    }

    #[test]
    fn partial_adjacent_dll_falls_back_to_bundled() {
        let root = TempDir::new("partial");
        let exe_dir = root.path().join("exe");
        let cache_root = root.path().join("cache");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::write(exe_dir.join(AVCODEC_DLL), b"only-one").unwrap();

        let chosen =
            resolve_dll_dir_with(&exe_dir, Some(&SAMPLE), |hash| cache_root.join(hash)).unwrap();
        assert_eq!(chosen, cache_root.join(SAMPLE.hash));
        assert_eq!(
            fs::read(chosen.join(AVUTIL_DLL)).unwrap(),
            b"fake-avutil-dll-bytes"
        );
        assert_eq!(
            fs::read(chosen.join(AVCODEC_DLL)).unwrap(),
            b"fake-avcodec-dll-bytes-longer"
        );
    }

    #[test]
    fn bundled_extracts_all_files_and_reuses_idempotently() {
        let root = TempDir::new("extract");
        let exe_dir = root.path().join("exe");
        let cache_root = root.path().join("cache");
        fs::create_dir_all(&exe_dir).unwrap();

        let first =
            resolve_dll_dir_with(&exe_dir, Some(&SAMPLE), |hash| cache_root.join(hash)).unwrap();
        assert_eq!(first, cache_root.join(SAMPLE.hash));
        assert_eq!(
            fs::read(first.join(AVUTIL_DLL)).unwrap(),
            b"fake-avutil-dll-bytes"
        );
        assert_eq!(
            fs::read(first.join(AVCODEC_DLL)).unwrap(),
            b"fake-avcodec-dll-bytes-longer"
        );
        assert_eq!(
            fs::read(first.join(FFMPEG_LICENSE_FILE)).unwrap(),
            b"LGPL v2.1 license text"
        );
        assert_eq!(
            fs::read(first.join(NV_LICENSE_FILE)).unwrap(),
            b"MIT license text"
        );

        let second =
            resolve_dll_dir_with(&exe_dir, Some(&SAMPLE), |hash| cache_root.join(hash)).unwrap();
        assert_eq!(second, first);

        let entries: Vec<_> = fs::read_dir(&first)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 4);
    }

    #[test]
    fn wrong_size_cached_file_is_repaired() {
        let root = TempDir::new("repair");
        let cache = root.path().join(SAMPLE.hash);
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join(AVCODEC_DLL), b"short").unwrap();

        extract_all(&cache, &SAMPLE).unwrap();
        assert_eq!(
            fs::read(cache.join(AVCODEC_DLL)).unwrap(),
            b"fake-avcodec-dll-bytes-longer"
        );
        let leftovers: Vec<_> = fs::read_dir(&cache)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn same_size_corruption_is_repaired_and_cache_hits_skip_decompression() {
        let root = TempDir::new("roundtrip");
        let target = root.path().join(AVUTIL_DLL);
        let file = SAMPLE.avutil;
        fs::write(&target, vec![0; file.size]).unwrap();
        extract_file(root.path(), AVUTIL_DLL, file).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"fake-avutil-dll-bytes");
        let invalid = Payload {
            compressed: b"broken",
            ..file
        };
        extract_file(root.path(), AVUTIL_DLL, invalid).unwrap();
        fs::remove_file(&target).unwrap();
        assert!(extract_file(root.path(), AVUTIL_DLL, invalid).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn no_bundled_returns_exe_dir() {
        let root = TempDir::new("unbundled");
        let exe_dir = root.path().join("exe");
        fs::create_dir_all(&exe_dir).unwrap();

        let chosen = resolve_dll_dir(&exe_dir, None).unwrap();
        assert_eq!(chosen, exe_dir);
    }

    #[test]
    fn concurrent_extraction_is_race_free() {
        let root = TempDir::new("concurrent");
        let cache = root.path().join(SAMPLE.hash);

        std::thread::scope(|scope| {
            for _ in 0..8 {
                let cache = &cache;
                scope.spawn(move || {
                    extract_all(cache, &SAMPLE).unwrap();
                });
            }
        });

        assert_eq!(
            fs::read(cache.join(AVUTIL_DLL)).unwrap(),
            b"fake-avutil-dll-bytes"
        );
        assert_eq!(
            fs::read(cache.join(AVCODEC_DLL)).unwrap(),
            b"fake-avcodec-dll-bytes-longer"
        );
        let leftovers: Vec<_> = fs::read_dir(&cache)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn cache_dir_includes_hash() {
        let dir = cache_dir("deadbeef01234567");
        let text = dir.to_string_lossy();
        assert!(text.contains("deadbeef01234567"), "unexpected path: {text}");
    }
}
