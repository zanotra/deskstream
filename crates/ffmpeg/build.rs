use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::path::PathBuf;

use flate2::{Compression, Crc, read::ZlibEncoder};
use sha2::{Digest, Sha256};

fn main() {
    println!("cargo::rustc-check-cfg=cfg(bundled_ffmpeg)");
    println!("cargo::rerun-if-env-changed=DESKSTREAM_FFMPEG_DIR");

    if env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }

    let Some(ffmpeg_dir) = env::var_os("DESKSTREAM_FFMPEG_DIR").filter(|v| !v.is_empty()) else {
        return;
    };
    let ffmpeg_dir = PathBuf::from(ffmpeg_dir);

    let avcodec = ffmpeg_dir.join("bin").join("avcodec-63.dll");
    let avutil = ffmpeg_dir.join("bin").join("avutil-61.dll");
    if !avcodec.is_file() || !avutil.is_file() {
        return;
    }

    let ffmpeg_license = ffmpeg_dir.join("COPYING.LGPLv2.1");
    let nv_license = ffmpeg_dir.join("nv-codec-headers-LICENSE");
    for required in [&ffmpeg_license, &nv_license] {
        assert!(
            required.is_file(),
            "DESKSTREAM_FFMPEG_DIR has FFmpeg DLLs but is missing required license file {}",
            required.display()
        );
    }

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    let mut hasher = Sha256::new();
    // Keep the cache key independent of compression settings and encoder versions.
    for (key, path) in [
        ("AVUTIL", avutil),
        ("AVCODEC", avcodec),
        ("FFMPEG_LICENSE", ffmpeg_license),
        ("NV_LICENSE", nv_license),
    ] {
        println!("cargo::rerun-if-changed={}", path.display());
        let bytes = fs::read(&path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
        let mut crc = Crc::new();
        crc.update(&bytes);
        let output = out.join(format!("{key}.zlib"));
        let mut compressed = Vec::new();
        ZlibEncoder::new(bytes.as_slice(), Compression::best())
            .read_to_end(&mut compressed)
            .unwrap_or_else(|err| panic!("failed to compress {}: {err}", path.display()));
        fs::write(&output, compressed)
            .unwrap_or_else(|err| panic!("failed to write {}: {err}", output.display()));
        println!(
            "cargo::rustc-env=DESKSTREAM_BUNDLED_{key}_PATH={}",
            output.display()
        );
        println!(
            "cargo::rustc-env=DESKSTREAM_BUNDLED_{key}_SIZE={}",
            bytes.len()
        );
        println!(
            "cargo::rustc-env=DESKSTREAM_BUNDLED_{key}_CRC={}",
            crc.sum()
        );
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    println!("cargo::rustc-cfg=bundled_ffmpeg");
    println!("cargo::rustc-env=DESKSTREAM_BUNDLED_FFMPEG_HASH={hex}");
}
