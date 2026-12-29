use std::io::Cursor;

use minisign::{KeyPair, PublicKeyBox};

use super::*;

const WINDOWS: &str = "-windows-x86_64.exe";

struct Signer(KeyPair);

impl Signer {
    fn new() -> Self {
        Self(
            KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
                .expect("a key pair"),
        )
    }
    fn key(&self) -> minisign_verify::PublicKey {
        let text = self.0.pk.to_box().map(PublicKeyBox::into_string);
        minisign_verify::PublicKey::decode(&text.expect("a public key")).expect("a minisign key")
    }
    fn sign(&self, sums: &str) -> String {
        minisign::sign(
            Some(&self.0.pk),
            &self.0.sk,
            Cursor::new(sums.as_bytes()),
            Some("deskstream v0.4.0"),
            None,
        )
        .expect("a signature")
        .into_string()
    }
}

fn digest(byte: u8) -> String {
    format!("{byte:02x}").repeat(32)
}

fn sums() -> String {
    format!(
        "{}  deskstream-0.4.0-macos-arm64.dmg\n\
         {}  deskstream-0.4.0-macos-arm64.zip\n\
         {} *deskstream-0.4.0-windows-x86_64.exe\n\
         {}  LICENSE.txt\n",
        digest(1),
        digest(2),
        digest(3),
        digest(4),
    )
}

#[test]
fn signed_sums_name_the_version_and_digest_of_this_computers_download() {
    let signer = Signer::new();
    let sums = sums();
    let release = Release::from_signed(&sums, &signer.sign(&sums), &signer.key(), WINDOWS)
        .expect("a release");
    assert_eq!(release.version, Version::new(0, 4, 0));
    assert_eq!(release.asset, "deskstream-0.4.0-windows-x86_64.exe");
    assert_eq!(release.sha256, [3; 32]);
    assert_eq!(
        release.download_url(),
        "https://github.com/zanotra/deskstream/releases/download/v0.4.0/deskstream-0.4.0-windows-x86_64.exe"
    );
    assert_eq!(
        notes_url(&release.version),
        "https://github.com/zanotra/deskstream/releases/tag/v0.4.0"
    );
    let mac = Release::from_signed(
        &sums,
        &signer.sign(&sums),
        &signer.key(),
        "-macos-arm64.zip",
    )
    .expect("a release");
    assert_eq!(mac.sha256, [2; 32]);
}

#[test]
fn sums_signed_by_another_key_or_changed_after_signing_are_refused() {
    let signer = Signer::new();
    let sums = sums();
    let signature = signer.sign(&sums);
    let other = Signer::new();
    let error = Release::from_signed(&sums, &signature, &other.key(), WINDOWS)
        .expect_err("another key")
        .to_string();
    assert!(error.contains("does not match its key"), "{error}");
    let changed = sums.replace(&digest(3), &digest(9));
    let error = Release::from_signed(&changed, &signature, &signer.key(), WINDOWS)
        .expect_err("changed sums")
        .to_string();
    assert!(error.contains("does not match its key"), "{error}");
    assert!(Release::from_signed(&sums, "not a signature", &signer.key(), WINDOWS).is_err());
}

#[test]
fn a_release_without_exactly_one_valid_download_for_this_computer_is_refused() {
    let signer = Signer::new();
    let refused = |sums: &str| {
        Release::from_signed(sums, &signer.sign(sums), &signer.key(), WINDOWS)
            .expect_err("refused")
            .to_string()
    };
    let none = format!("{}  deskstream-0.4.0-macos-arm64.dmg\n", digest(1));
    assert!(refused(&none).contains("no download for this computer"));
    let two = format!(
        "{0}  deskstream-0.4.0-windows-x86_64.exe\n{0}  deskstream-0.5.0-windows-x86_64.exe\n",
        digest(1)
    );
    assert!(refused(&two).contains("more than one download"));
    let version = format!("{}  deskstream-next-windows-x86_64.exe\n", digest(1));
    assert!(refused(&version).contains("no valid version"));
    let short = "abcd  deskstream-0.4.0-windows-x86_64.exe\n";
    assert!(refused(short).contains("no valid digest"));
}

#[test]
fn a_prerelease_version_keeps_its_suffix() {
    let signer = Signer::new();
    let sums = format!("{}  deskstream-0.4.0-rc.1-windows-x86_64.exe\n", digest(1));
    let release = Release::from_signed(&sums, &signer.sign(&sums), &signer.key(), WINDOWS)
        .expect("a release");
    assert_eq!(release.version, Version::parse("0.4.0-rc.1").unwrap());
}

#[test]
fn the_release_key_is_a_minisign_public_key() {
    release_key();
}

#[test]
fn a_download_is_kept_only_when_its_digest_is_the_signed_one() {
    let data = vec![7u8; 600 * 1024];
    let sha256: [u8; 32] = Sha256::digest(&data).into();
    let mut seen = Vec::new();
    let mut out = Vec::new();
    copy_verified(
        &mut Cursor::new(&data),
        &mut out,
        &sha256,
        Some(data.len() as u64),
        &mut |done, total| seen.push((done, total)),
    )
    .expect("verified");
    assert_eq!(out, data);
    assert_eq!(
        seen.last(),
        Some(&(data.len() as u64, Some(data.len() as u64)))
    );
    assert!(seen.windows(2).all(|pair| pair[0].0 < pair[1].0));

    let error = copy_verified(
        &mut Cursor::new(&data[1..]),
        &mut Vec::new(),
        &sha256,
        None,
        &mut |_, _| {},
    )
    .expect_err("a short download")
    .to_string();
    assert!(error.contains("signed checksum"), "{error}");
}

#[test]
fn a_staged_download_is_checked_again_before_it_is_installed() {
    let signer = Signer::new();
    let staged = tempfile::tempdir().expect("a folder");
    let data = b"the new copy";
    let hex: String = Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let sums = format!("{hex}  deskstream-0.4.0-windows-x86_64.exe\n");
    let release = Release::from_signed(&sums, &signer.sign(&sums), &signer.key(), WINDOWS)
        .expect("a release");
    write_proof(&release, staged.path()).expect("written");
    let download = staged.path().join(&release.asset);
    std::fs::write(&download, data).expect("written");
    let to = tempfile::tempdir().expect("a folder");
    let to = to.path().join("deskstream.exe.new");
    let copy = |key: &Signer, current| {
        copy_staged(staged.path(), &to, &key.key(), WINDOWS, &current)
            .map_err(|error| format!("{error:#}"))
    };
    copy(&signer, Version::new(0, 3, 0)).expect("copied");
    assert_eq!(std::fs::read(&to).expect("the copy"), data);

    // Neither the same release again, nor an old one, nor one somebody else signed or changed.
    let error = copy(&signer, Version::new(0, 4, 0)).expect_err("not newer");
    assert!(error.contains("not newer"), "{error}");
    let error = copy(&Signer::new(), Version::new(0, 3, 0)).expect_err("another key");
    assert!(error.contains("does not match its key"), "{error}");
    std::fs::write(&download, b"another copy").expect("written");
    let error = copy(&signer, Version::new(0, 3, 0)).expect_err("changed");
    assert!(error.contains("signed checksum"), "{error}");
}

/// What the release workflow publishes: sums signed by the minisign tool, here with a throwaway
/// key whose secret half is gone.
#[test]
fn the_minisign_tools_signatures_verify() {
    let key = minisign_verify::PublicKey::decode(include_str!("testdata/key.pub")).expect("a key");
    let sums = include_str!("testdata/SHA256SUMS.txt");
    let signature = include_str!("testdata/SHA256SUMS.txt.minisig");
    let release =
        Release::from_signed(sums, signature, &key, "-macos-arm64.zip").expect("a release");
    assert_eq!(release.version, Version::new(0, 4, 0));
    assert_eq!(release.sha256, [0x22; 32]);
    let changed = sums.replace("LICENSE", "LICENCE");
    assert!(Release::from_signed(&changed, signature, &key, "-macos-arm64.zip").is_err());
}
