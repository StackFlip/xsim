//! Pinned `StackFlip` `xsim-runtime` OCI image digest parsing and validation (`pins/oci.toml`).

use std::fmt;

use serde::{Deserialize, Serialize};

/// Parsed OCI image pin record from `pins/oci.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciImagePin {
    pub schema_version: u32,
    pub milestone: String,
    pub repository: String,
    pub local_tag: String,
    pub tag: String,
    pub digest: String,
    pub image_id: String,
    pub platform: String,
}

/// Errors returned when parsing or validating `pins/oci.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OciPinError {
    Toml(String),
    UnsupportedSchema(u32),
    EmptyField(&'static str),
    InvalidDigest(String),
    InvalidImageId(String),
}

impl fmt::Display for OciPinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Toml(msg) => write!(f, "invalid oci.toml syntax: {msg}"),
            Self::UnsupportedSchema(ver) => write!(f, "unsupported oci.toml schema {ver}"),
            Self::EmptyField(field) => write!(f, "oci.toml field {field:?} cannot be empty"),
            Self::InvalidDigest(digest) => {
                write!(
                    f,
                    "oci.toml digest {digest:?} must be \"sha256:\" + 64 lowercase hex chars"
                )
            }
            Self::InvalidImageId(id) => {
                write!(f, "oci.toml image_id {id:?} must be 64 lowercase hex chars")
            }
        }
    }
}

impl std::error::Error for OciPinError {}

impl OciImagePin {
    /// Parse and validate an OCI pin TOML document.
    ///
    /// # Errors
    /// Returns [`OciPinError`] if TOML syntax, schema version, digest, or required fields are invalid.
    pub fn parse_toml(raw: &str) -> Result<Self, OciPinError> {
        let parsed: Self = toml::from_str(raw).map_err(|err| OciPinError::Toml(err.to_string()))?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Return immutable OCI image reference (`<repository>@<digest>`).
    #[must_use]
    pub fn pinned_ref(&self) -> String {
        format!("{}@{}", self.repository, self.digest)
    }

    fn validate(&self) -> Result<(), OciPinError> {
        if self.schema_version != 1 {
            return Err(OciPinError::UnsupportedSchema(self.schema_version));
        }
        for (field, value) in [
            ("milestone", &self.milestone),
            ("repository", &self.repository),
            ("local_tag", &self.local_tag),
            ("tag", &self.tag),
            ("platform", &self.platform),
        ] {
            if value.trim().is_empty() {
                return Err(OciPinError::EmptyField(field));
            }
        }
        let Some(hex_digest) = self.digest.strip_prefix("sha256:") else {
            return Err(OciPinError::InvalidDigest(self.digest.clone()));
        };
        if !is_lower_hex64(hex_digest) {
            return Err(OciPinError::InvalidDigest(self.digest.clone()));
        }
        if !is_lower_hex64(&self.image_id) {
            return Err(OciPinError::InvalidImageId(self.image_id.clone()));
        }
        Ok(())
    }
}

fn is_lower_hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pins::ForkManifest;

    const CHECKED_IN_OCI_PIN: &str = include_str!("../../../pins/oci.toml");
    const CHECKED_IN_FORKS: &str = include_str!("../../../pins/forks.toml");

    #[test]
    fn checked_in_oci_pin_is_valid_and_matches_forks_milestone() {
        let oci = OciImagePin::parse_toml(CHECKED_IN_OCI_PIN).unwrap();
        let forks = ForkManifest::parse_toml(CHECKED_IN_FORKS).unwrap();
        assert_eq!(oci.schema_version, 1);
        assert_eq!(oci.milestone, forks.milestone);
        assert_eq!(oci.milestone, "v1-dev");
        assert_eq!(oci.tag, "v1-dev");
        assert_eq!(oci.local_tag, "localhost/xsim-runtime:v1-dev");
        assert!(
            oci.pinned_ref()
                .starts_with("ghcr.io/stackflip/xsim-runtime@sha256:")
        );
    }

    #[test]
    fn rejects_invalid_schema_digest_and_image_id() {
        let oci = OciImagePin::parse_toml(CHECKED_IN_OCI_PIN).unwrap();

        let bad_schema = CHECKED_IN_OCI_PIN.replace("schema_version = 1", "schema_version = 2");
        assert_eq!(
            OciImagePin::parse_toml(&bad_schema).unwrap_err(),
            OciPinError::UnsupportedSchema(2)
        );

        let bad_digest = CHECKED_IN_OCI_PIN.replace(&oci.digest, "sha256:bad");
        assert!(matches!(
            OciImagePin::parse_toml(&bad_digest),
            Err(OciPinError::InvalidDigest(_))
        ));

        let bad_id = CHECKED_IN_OCI_PIN.replace(&oci.image_id, "XYZ");
        assert!(matches!(
            OciImagePin::parse_toml(&bad_id),
            Err(OciPinError::InvalidImageId(_))
        ));
    }
}
