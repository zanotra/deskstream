//! Finding, verifying and installing a newer DeskStream release.
//!
//! Each release publishes `SHA256SUMS.txt`, signed with the release key in `release-key.pub`
//! (`SHA256SUMS.txt.minisig`). The newest release's two files say which version it is and the
//! digest of each download, so nothing is trusted that the key did not sign: not GitHub's API,
//! not a redirect, not the file served.

// Linux builds only run the tests: nothing installs there.
#![cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]

use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use sha2::{Digest, Sha256};

pub use semver::Version;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::{Staged, Swapped, cleanup, stage, wait_for_exit};
#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::{Staged, Swapped, cleanup, folder_takes_files, install, stage, wait_for_exit};

const RELEASES: &str = "https://github.com/zanotra/deskstream/releases";
const SUMS: &str = "SHA256SUMS.txt";
const RELEASE_KEY: &str = include_str!("../release-key.pub");
/// The end of this computer's download's name, after `deskstream-<version>`.
#[cfg(target_os = "macos")]
const PLATFORM: &str = "-macos-arm64.zip";
#[cfg(windows)]
const PLATFORM: &str = "-windows-x86_64.exe";
/// Larger than any sums file or signature; a bigger answer is not one.
const TEXT_LIMIT: u64 = 64 * 1024;

/// A release newer than this copy, as its signed sums describe it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// This computer's download, named as published.
    asset: String,
    sha256: [u8; 32],
    /// What proves the two above, for a copy with other rights to check again.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    sums: String,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    signature: String,
}

/// The page with a release's notes.
pub fn notes_url(version: &Version) -> String {
    format!("{RELEASES}/tag/v{version}")
}

impl Release {
    fn download_url(&self) -> String {
        format!("{RELEASES}/download/v{}/{}", self.version, self.asset)
    }

    /// Reads the release from its sums once the signature over them checks out with `key`.
    fn from_signed(
        sums: &str,
        signature: &str,
        key: &minisign_verify::PublicKey,
        platform: &str,
    ) -> Result<Self> {
        let signed = minisign_verify::Signature::decode(signature)
            .map_err(|error| anyhow!("the release's signature is unreadable: {error}"))?;
        key.verify(sums.as_bytes(), &signed, false)
            .map_err(|error| anyhow!("the release's signature does not match its key: {error}"))?;
        let mut found = None;
        for line in sums.lines().filter(|line| !line.trim().is_empty()) {
            let (digest, name) = line
                .split_once(' ')
                .with_context(|| format!("unreadable line in {SUMS}: {line}"))?;
            // sha256sum marks binary files with '*' and text files with a second space.
            let name = name.trim_start_matches([' ', '*']);
            let Some(version) = name
                .strip_prefix("deskstream-")
                .and_then(|rest| rest.strip_suffix(platform))
            else {
                continue;
            };
            ensure!(
                found.is_none(),
                "{SUMS} lists more than one download for this computer"
            );
            let version = Version::parse(version)
                .with_context(|| format!("{name} in {SUMS} has no valid version"))?;
            found = Some(Self {
                version,
                asset: name.to_owned(),
                sha256: parse_digest(digest)
                    .with_context(|| format!("{name} in {SUMS} has no valid digest"))?,
                sums: sums.to_owned(),
                signature: signature.to_owned(),
            });
        }
        found.context("the latest release has no download for this computer")
    }
}

fn parse_digest(hex: &str) -> Option<[u8; 32]> {
    let mut digest = [0; 32];
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    for (byte, pair) in digest.iter_mut().zip(hex.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(digest)
}

fn release_key() -> minisign_verify::PublicKey {
    // Checked by the tests: the key is part of the source.
    #[allow(clippy::expect_used)]
    minisign_verify::PublicKey::decode(RELEASE_KEY).expect("release-key.pub is a minisign key")
}

fn agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        // The operating system's roots, so a proxy's own authority is trusted where the OS trusts it.
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(std::sync::Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(concat!("deskstream/", env!("CARGO_PKG_VERSION")))
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        // A connection that goes quiet mid-download fails instead of holding the update.
        .timeout_per_read(Some(Duration::from_secs(30)))
        .build()
        .into()
}

fn text(agent: &ureq::Agent, url: &str) -> Result<String> {
    agent
        .get(url)
        .call()
        .with_context(|| format!("could not fetch {url}"))?
        .body_mut()
        .with_config()
        .limit(TEXT_LIMIT)
        .read_to_string()
        .with_context(|| format!("could not read {url}"))
}

/// Asks GitHub for the latest release, and returns it if it is newer than this build.
#[cfg(any(target_os = "macos", windows))]
pub fn check() -> Result<Option<Release>> {
    let current = Version::parse(env!("CARGO_PKG_VERSION")).context("this build's version")?;
    let agent = agent();
    let latest = format!("{RELEASES}/latest/download");
    let sums = text(&agent, &format!("{latest}/{SUMS}"))?;
    let signature = text(&agent, &format!("{latest}/{SUMS}.minisig"))?;
    let release = Release::from_signed(&sums, &signature, &release_key(), PLATFORM)?;
    Ok((release.version > current).then_some(release))
}

/// Writes the release's download to `path`, calling `progress` with the bytes so far and the
/// total when known, and fails unless its digest is the signed one.
fn download(
    release: &Release,
    path: &Path,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<()> {
    let url = release.download_url();
    let mut response = agent()
        .get(&url)
        .call()
        .with_context(|| format!("could not download {url}"))?;
    let total = response.body().content_length();
    let mut body = response.body_mut().with_config().limit(u64::MAX).reader();
    write_verified(&mut body, path, &release.sha256, total, progress)
        .with_context(|| format!("could not download {url}"))
}

/// Writes `from` to a new file at `path`, and fails unless its digest is `sha256`.
fn write_verified(
    from: &mut dyn Read,
    path: &Path,
    sha256: &[u8; 32],
    total: Option<u64>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<()> {
    let file =
        File::create(path).with_context(|| format!("could not create {}", path.display()))?;
    let mut out = BufWriter::new(file);
    copy_verified(from, &mut out, sha256, total, progress)?;
    let file = out
        .into_inner()
        .map_err(|error| error.into_error())
        .with_context(|| format!("could not write {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("could not write {}", path.display()))
}

/// Writes the proof of `release` into `dir`, beside its download.
#[cfg(any(windows, test))]
fn write_proof(release: &Release, dir: &Path) -> Result<()> {
    for (name, text) in [
        (SUMS.to_owned(), &release.sums),
        (format!("{SUMS}.minisig"), &release.signature),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, text)
            .with_context(|| format!("could not write {}", path.display()))?;
    }
    Ok(())
}

/// Copies the download in `dir` to `path` if `key` signed it and it is newer than `current`.
/// Nothing in `dir` is trusted: an administrator's copy runs this on a folder that any program of
/// the user can write to, so what lands at `path` is what was checked, whatever happens in `dir`
/// meanwhile, and an old release cannot be brought back this way.
#[cfg(any(windows, test))]
fn copy_staged(
    dir: &Path,
    path: &Path,
    key: &minisign_verify::PublicKey,
    platform: &str,
    current: &Version,
) -> Result<()> {
    let read = |name: &str| {
        let path = dir.join(name);
        let mut text = String::new();
        File::open(&path)
            .and_then(|file| file.take(TEXT_LIMIT).read_to_string(&mut text))
            .with_context(|| format!("could not read {}", path.display()))?;
        anyhow::Ok(text)
    };
    let release = Release::from_signed(
        &read(SUMS)?,
        &read(&format!("{SUMS}.minisig"))?,
        key,
        platform,
    )?;
    ensure!(
        release.version > *current,
        "version {} is not newer than {current}",
        release.version
    );
    let from = dir.join(&release.asset);
    let mut file =
        File::open(&from).with_context(|| format!("could not open {}", from.display()))?;
    write_verified(&mut file, path, &release.sha256, None, &mut |_, _| {})
        .with_context(|| format!("could not copy {}", from.display()))
}

fn copy_verified(
    from: &mut dyn Read,
    to: &mut dyn Write,
    sha256: &[u8; 32],
    total: Option<u64>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<()> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 256 * 1024];
    let mut done = 0;
    loop {
        let n = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("the download stopped"),
        };
        hasher.update(&buffer[..n]);
        to.write_all(&buffer[..n]).context("could not save it")?;
        done += n as u64;
        progress(done, total);
    }
    if hasher.finalize().as_slice() != sha256 {
        bail!("the download does not match the release's signed checksum");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
