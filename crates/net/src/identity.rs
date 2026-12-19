//! Each machine's long-lived identity: a self-signed certificate whose SHA-256 fingerprint is what
//! the other side pins after pairing. Nothing here trusts a certificate authority.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    pub fn of(cert: &CertificateDer<'_>) -> Self {
        Self(Sha256::digest(cert.as_ref()).into())
    }

    /// The first eight bytes, enough for a person to tell two machines apart in a list.
    pub fn short(&self) -> String {
        self.to_string()[..23].to_owned()
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, byte) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(":")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({})", self.short())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("fingerprint is not 32 colon-separated hex bytes")]
pub struct BadFingerprint;

impl FromStr for Fingerprint {
    type Err = BadFingerprint;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut bytes = [0u8; 32];
        let mut parts = text.split(':');
        for byte in &mut bytes {
            let part = parts.next().ok_or(BadFingerprint)?;
            if part.len() != 2 {
                return Err(BadFingerprint);
            }
            *byte = u8::from_str_radix(part, 16).map_err(|_| BadFingerprint)?;
        }
        if parts.next().is_some() {
            return Err(BadFingerprint);
        }
        Ok(Self(bytes))
    }
}

impl Serialize for Fingerprint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Fingerprint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

pub struct Identity {
    pub cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Self {
            cert: self.cert.clone(),
            key: self.key.clone_key(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("could not read or write {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("could not generate a certificate: {0}")]
    Generate(#[from] rcgen::Error),
}

impl Identity {
    pub fn generate() -> Result<Self, IdentityError> {
        // The name is never checked: peers pin the fingerprint, not a name.
        let certified = rcgen::generate_simple_self_signed(vec!["deskstream".to_owned()])?;
        Ok(Self {
            cert: certified.cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()),
        })
    }

    /// Loads the identity kept in `dir`, creating it on first use.
    pub fn load_or_create(dir: &Path) -> Result<Self, IdentityError> {
        let cert_path = dir.join("identity.cert.der");
        let key_path = dir.join("identity.key.der");
        let io_at = |path: &Path| {
            let path = path.to_owned();
            move |source| IdentityError::Io { path, source }
        };
        match (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            (Ok(cert), Ok(key)) => {
                return Ok(Self {
                    cert: CertificateDer::from(cert),
                    key: PrivatePkcs8KeyDer::from(key),
                });
            }
            (Err(error), _) if error.kind() != io::ErrorKind::NotFound => {
                return Err(io_at(&cert_path)(error));
            }
            (_, Err(error)) if error.kind() != io::ErrorKind::NotFound => {
                return Err(io_at(&key_path)(error));
            }
            _ => {}
        }
        let identity = Self::generate()?;
        std::fs::create_dir_all(dir).map_err(io_at(dir))?;
        crate::store::write_private(&key_path, identity.key.secret_pkcs8_der())
            .map_err(io_at(&key_path))?;
        crate::store::write_private(&cert_path, identity.cert.as_ref())
            .map_err(io_at(&cert_path))?;
        Ok(identity)
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.cert)
    }

    pub(crate) fn chain(&self) -> Vec<CertificateDer<'static>> {
        vec![self.cert.clone()]
    }

    pub(crate) fn key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(self.key.clone_key())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_persists_across_loads() {
        let dir = tempfile::tempdir().unwrap();
        let first = Identity::load_or_create(dir.path()).unwrap();
        let second = Identity::load_or_create(dir.path()).unwrap();
        assert_eq!(first.fingerprint(), second.fingerprint());
    }

    #[test]
    fn fingerprint_text_round_trips() {
        let fingerprint = Identity::generate().unwrap().fingerprint();
        assert_eq!(
            fingerprint.to_string().parse::<Fingerprint>().unwrap(),
            fingerprint
        );
        assert!("00:11".parse::<Fingerprint>().is_err());
    }
}
