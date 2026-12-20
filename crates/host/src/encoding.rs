//! Successful NVENC probes belong to one adapter and driver.

use std::path::Path;

use deskstream_proto::control::VideoFormat;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Encoding {
    gpu: String,
    formats: Vec<VideoFormat>,
}

pub fn load(path: &Path, gpu: &str) -> Option<Vec<VideoFormat>> {
    if gpu.is_empty() {
        return None;
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "cannot read encoder cache");
            return None;
        }
    };
    let cached: Encoding = serde_json::from_slice(&bytes)
        .inspect_err(|error| {
            tracing::warn!(%error, path = %path.display(), "invalid encoder cache");
        })
        .ok()?;
    (cached.gpu == gpu && !cached.formats.is_empty()).then_some(cached.formats)
}

pub fn save(path: &Path, gpu: String, formats: &[VideoFormat]) -> anyhow::Result<()> {
    if !gpu.is_empty() && !formats.is_empty() {
        let bytes = serde_json::to_vec(&Encoding {
            gpu,
            formats: formats.to_vec(),
        })?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, bytes)?;
        std::fs::rename(temp, path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_requires_the_same_gpu_and_driver() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host/encoding.json");
        assert!(load(&path, "gpu1 driver1").is_none());
        save(&path, "gpu1 driver1".into(), &VideoFormat::ALL).unwrap();
        assert_eq!(load(&path, "gpu1 driver1").unwrap(), VideoFormat::ALL);
        assert!(load(&path, "gpu1 driver2").is_none());
        assert!(load(&path, "gpu2 driver1").is_none());
        assert!(load(&path, "").is_none());
        save(&path, "gpu1 driver2".into(), &[VideoFormat::H264]).unwrap();
        assert_eq!(load(&path, "gpu1 driver2").unwrap(), [VideoFormat::H264]);
        std::fs::write(&path, b"{").unwrap();
        assert!(load(&path, "gpu1 driver2").is_none());
    }
}
