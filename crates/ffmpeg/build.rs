use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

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

    let avcodec = canonical(&avcodec);
    let avutil = canonical(&avutil);
    let ffmpeg_license = canonical(&ffmpeg_license);
    let nv_license = canonical(&nv_license);

    for path in [&avcodec, &avutil, &ffmpeg_license, &nv_license] {
        println!("cargo::rerun-if-changed={}", path.display());
    }

    let hash = content_hash(&[&avutil, &avcodec, &ffmpeg_license, &nv_license]);
    println!("cargo::rustc-cfg=bundled_ffmpeg");
    println!(
        "cargo::rustc-env=DESKSTREAM_BUNDLED_AVCODEC_PATH={}",
        avcodec.display()
    );
    println!(
        "cargo::rustc-env=DESKSTREAM_BUNDLED_AVUTIL_PATH={}",
        avutil.display()
    );
    println!(
        "cargo::rustc-env=DESKSTREAM_BUNDLED_FFMPEG_LICENSE_PATH={}",
        ffmpeg_license.display()
    );
    println!(
        "cargo::rustc-env=DESKSTREAM_BUNDLED_NV_LICENSE_PATH={}",
        nv_license.display()
    );
    println!("cargo::rustc-env=DESKSTREAM_BUNDLED_FFMPEG_HASH={hash}");
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path)
        .unwrap_or_else(|err| panic!("failed to resolve {}: {err}", path.display()))
}

fn content_hash(paths: &[&PathBuf]) -> String {
    let mut hasher = Sha256::new();
    for path in paths {
        let bytes =
            fs::read(path).unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}
