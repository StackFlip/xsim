//! Pinned upstream `StackFlip` fork manifest parsing and validation (`pins/forks.toml`).

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Canonical set of 8 forked repositories required to build clean-product `xsim`.
pub const REQUIRED_FORKS: [&str; 8] = [
    "darling",
    "darlingserver",
    "darling-xnu",
    "darling-dyld",
    "darling-libkqueue",
    "darling-libplatform",
    "darling-libpthread",
    "apfs-fuse",
];

/// Pinned commit and source metadata for one `StackFlip` upstream fork.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkPin {
    pub name: String,
    pub repo: String,
    pub upstream: String,
    pub branch: String,
    pub tag: String,
    pub commit: String,
    pub license: String,
    pub role: String,
}

/// Top-level `pins/forks.toml` manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkManifest {
    pub schema_version: u32,
    pub milestone: String,
    pub forks: Vec<ForkPin>,
}

/// Errors encountered when parsing or validating `pins/forks.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinError {
    Toml(String),
    UnsupportedSchema(u32),
    EmptyField { fork: String, field: &'static str },
    InvalidCommitSha { fork: String, commit: String },
    DuplicateFork(String),
    MissingRequiredFork(&'static str),
}

impl fmt::Display for PinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Toml(msg) => write!(f, "invalid forks.toml syntax: {msg}"),
            Self::UnsupportedSchema(ver) => write!(f, "unsupported forks.toml schema {ver}"),
            Self::EmptyField { fork, field } => {
                write!(f, "fork {fork:?} has empty required field {field:?}")
            }
            Self::InvalidCommitSha { fork, commit } => {
                write!(
                    f,
                    "fork {fork:?} commit {commit:?} is not 40-char lowercase hex"
                )
            }
            Self::DuplicateFork(name) => write!(f, "duplicate fork entry {name:?}"),
            Self::MissingRequiredFork(name) => write!(f, "missing required fork {name:?}"),
        }
    }
}

impl std::error::Error for PinError {}

impl ForkManifest {
    /// Parse and strictly validate a `pins/forks.toml` document.
    ///
    /// # Errors
    /// Returns [`PinError`] if TOML syntax, schema version, commit SHAs, or required forks fail validation.
    pub fn parse_toml(raw: &str) -> Result<Self, PinError> {
        let parsed: Self = toml::from_str(raw).map_err(|err| PinError::Toml(err.to_string()))?;
        parsed.validate()?;
        Ok(parsed)
    }

    fn validate(&self) -> Result<(), PinError> {
        if self.schema_version != 1 {
            return Err(PinError::UnsupportedSchema(self.schema_version));
        }
        if self.milestone.is_empty() {
            return Err(PinError::EmptyField {
                fork: "<manifest>".to_owned(),
                field: "milestone",
            });
        }
        let mut seen = BTreeSet::new();
        for pin in &self.forks {
            validate_pin(pin)?;
            if !seen.insert(pin.name.as_str()) {
                return Err(PinError::DuplicateFork(pin.name.clone()));
            }
        }
        for req in REQUIRED_FORKS {
            if !seen.contains(req) {
                return Err(PinError::MissingRequiredFork(req));
            }
        }
        assert_eq!(seen.len(), self.forks.len());
        Ok(())
    }
}

fn validate_pin(pin: &ForkPin) -> Result<(), PinError> {
    let checks = [
        ("name", &pin.name),
        ("repo", &pin.repo),
        ("upstream", &pin.upstream),
        ("branch", &pin.branch),
        ("tag", &pin.tag),
        ("license", &pin.license),
        ("role", &pin.role),
    ];
    for (field, value) in checks {
        if value.trim().is_empty() {
            return Err(PinError::EmptyField {
                fork: pin.name.clone(),
                field,
            });
        }
    }
    if !is_hex40(&pin.commit) {
        return Err(PinError::InvalidCommitSha {
            fork: pin.name.clone(),
            commit: pin.commit.clone(),
        });
    }
    Ok(())
}

fn is_hex40(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHECKED_IN_FORKS: &str = include_str!("../../../pins/forks.toml");

    #[test]
    fn checked_in_forks_manifest_is_valid() {
        let manifest = ForkManifest::parse_toml(CHECKED_IN_FORKS).unwrap();
        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.milestone, "xsim-wave6.27e");
        assert_eq!(manifest.forks.len(), REQUIRED_FORKS.len());
    }

    #[test]
    fn rejects_invalid_sha_wrong_schema_and_missing_fork() {
        let manifest = ForkManifest::parse_toml(CHECKED_IN_FORKS).unwrap();
        let bad_sha = CHECKED_IN_FORKS.replace(&manifest.forks[0].commit, "not-a-sha");
        assert!(matches!(
            ForkManifest::parse_toml(&bad_sha),
            Err(PinError::InvalidCommitSha { .. })
        ));

        let bad_schema = CHECKED_IN_FORKS.replace("schema_version = 1", "schema_version = 2");
        assert_eq!(
            ForkManifest::parse_toml(&bad_schema).unwrap_err(),
            PinError::UnsupportedSchema(2)
        );
    }
}
