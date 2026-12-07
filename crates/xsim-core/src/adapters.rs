//! Migrated C/ASM/ObjC/H adapter manifest parsing and streaming SHA-256 verification (`adapters/MANIFEST.toml`).

use std::collections::BTreeSet;
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Streaming read buffer size (`16 KiB`) used when hashing adapter files on disk.
pub const STREAM_CHUNK_BYTES: usize = 16_384;
/// Upper bound on total adapter files scanned on disk to keep directory walks bounded.
pub const MAX_ADAPTER_FILES: usize = 4096;

/// Functional group owning a migrated adapter source or header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdapterGroup {
    Kernel,
    Display,
    Networking,
}

impl AdapterGroup {
    const fn dir_prefix(self) -> &'static str {
        match self {
            Self::Kernel => "kernel/",
            Self::Display => "display/",
            Self::Networking => "networking/",
        }
    }
}

/// One migrated adapter entry recorded in `adapters/MANIFEST.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterFile {
    pub path: String,
    pub group: AdapterGroup,
    pub sha256: String,
}

/// Top-level `adapters/MANIFEST.toml` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterManifest {
    pub schema_version: u32,
    pub milestone: String,
    pub files: Vec<AdapterFile>,
}

/// Errors validating `adapters/MANIFEST.toml` syntax or verifying files on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterManifestError {
    Toml(String),
    UnsupportedSchema(u32),
    EmptyField(&'static str),
    UnsafeRelativePath {
        path: String,
        group: AdapterGroup,
    },
    InvalidSha256 {
        path: String,
        sha256: String,
    },
    DuplicatePath(String),
    MissingOnDisk(String),
    HashMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    UnlistedOnDisk(String),
    Io(String),
    TooManyFiles(usize),
}

impl fmt::Display for AdapterManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Toml(msg) => write!(f, "invalid adapters/MANIFEST.toml syntax: {msg}"),
            Self::UnsupportedSchema(v) => write!(f, "unsupported adapters manifest schema {v}"),
            Self::EmptyField(field) => write!(f, "adapters manifest empty field {field:?}"),
            Self::UnsafeRelativePath { path, group } => {
                write!(
                    f,
                    "adapter path {path:?} is invalid or outside {group:?} directory"
                )
            }
            Self::InvalidSha256 { path, sha256 } => {
                write!(
                    f,
                    "adapter {path:?} sha256 {sha256:?} is not 64-char lowercase hex"
                )
            }
            Self::DuplicatePath(p) => write!(f, "duplicate adapter path {p:?}"),
            Self::MissingOnDisk(p) => write!(f, "missing adapter file on disk: {p:?}"),
            Self::HashMismatch {
                path,
                expected,
                actual,
            } => write!(
                f,
                "adapter {path:?} hash mismatch: expected {expected}, got {actual}"
            ),
            Self::UnlistedOnDisk(p) => write!(f, "unlisted file under adapters/: {p:?}"),
            Self::Io(msg) => write!(f, "adapter verification I/O error: {msg}"),
            Self::TooManyFiles(limit) => write!(f, "adapter directory exceeded {limit} files"),
        }
    }
}

impl std::error::Error for AdapterManifestError {}

impl AdapterManifest {
    /// Parse and validate metadata invariants of an `adapters/MANIFEST.toml` string.
    ///
    /// # Errors
    /// Returns [`AdapterManifestError`] if syntax, schema version, relative paths, or SHA-256 digests are invalid.
    pub fn parse_toml(raw: &str) -> Result<Self, AdapterManifestError> {
        let parsed: Self =
            toml::from_str(raw).map_err(|err| AdapterManifestError::Toml(err.to_string()))?;
        parsed.validate_metadata()?;
        Ok(parsed)
    }

    /// Verify every listed file against `adapters_root` using streaming SHA-256 and ensure zero unlisted files exist.
    ///
    /// # Errors
    /// Returns [`AdapterManifestError`] on missing files, hash mismatches, I/O errors, or extra unlisted files.
    pub fn verify_directory(&self, adapters_root: &Path) -> Result<(), AdapterManifestError> {
        self.validate_metadata()?;
        let mut expected = BTreeSet::new();
        for entry in &self.files {
            let full_path = adapters_root.join(&entry.path);
            if !full_path.is_file() {
                return Err(AdapterManifestError::MissingOnDisk(entry.path.clone()));
            }
            let actual = sha256_streaming(&full_path)?;
            if actual != entry.sha256 {
                return Err(AdapterManifestError::HashMismatch {
                    path: entry.path.clone(),
                    expected: entry.sha256.clone(),
                    actual,
                });
            }
            expected.insert(entry.path.as_str());
        }
        for disk_rel in list_relative_files(adapters_root)? {
            if disk_rel != "MANIFEST.toml" && !expected.contains(disk_rel.as_str()) {
                return Err(AdapterManifestError::UnlistedOnDisk(disk_rel));
            }
        }
        Ok(())
    }

    fn validate_metadata(&self) -> Result<(), AdapterManifestError> {
        if self.schema_version != 1 {
            return Err(AdapterManifestError::UnsupportedSchema(self.schema_version));
        }
        if self.milestone.trim().is_empty() {
            return Err(AdapterManifestError::EmptyField("milestone"));
        }
        let mut seen = BTreeSet::new();
        for entry in &self.files {
            if !is_safe_group_path(&entry.path, entry.group) {
                return Err(AdapterManifestError::UnsafeRelativePath {
                    path: entry.path.clone(),
                    group: entry.group,
                });
            }
            if !is_hex64(&entry.sha256) {
                return Err(AdapterManifestError::InvalidSha256 {
                    path: entry.path.clone(),
                    sha256: entry.sha256.clone(),
                });
            }
            if !seen.insert(entry.path.as_str()) {
                return Err(AdapterManifestError::DuplicatePath(entry.path.clone()));
            }
        }
        Ok(())
    }
}

fn is_safe_group_path(rel: &str, group: AdapterGroup) -> bool {
    if !rel.starts_with(group.dir_prefix()) {
        return false;
    }
    let path = Path::new(rel);
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn sha256_streaming(path: &Path) -> Result<String, AdapterManifestError> {
    let mut file = File::open(path).map_err(|err| AdapterManifestError::Io(err.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; STREAM_CHUNK_BYTES];
    loop {
        let count = file
            .read(&mut buf)
            .map_err(|err| AdapterManifestError::Io(err.to_string()))?;
        if count == 0 {
            break;
        }
        let slice = buf
            .get(..count)
            .ok_or_else(|| AdapterManifestError::Io("read exceeded buffer".to_owned()))?;
        hasher.update(slice);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

fn list_relative_files(root: &Path) -> Result<Vec<String>, AdapterManifestError> {
    let mut files = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let dir = if rel_dir.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&rel_dir)
        };
        let rd = fs::read_dir(&dir).map_err(|err| AdapterManifestError::Io(err.to_string()))?;
        for item in rd {
            let entry = item.map_err(|err| AdapterManifestError::Io(err.to_string()))?;
            let child_rel = rel_dir.join(entry.file_name());
            let file_type = entry
                .file_type()
                .map_err(|err| AdapterManifestError::Io(err.to_string()))?;
            if file_type.is_dir() {
                stack.push(child_rel);
            } else if file_type.is_file() {
                let text = child_rel.to_str().ok_or_else(|| {
                    AdapterManifestError::Io("non-UTF8 filename in adapters/".to_owned())
                })?;
                files.push(text.replace('\\', "/"));
                if files.len() > MAX_ADAPTER_FILES {
                    return Err(AdapterManifestError::TooManyFiles(MAX_ADAPTER_FILES));
                }
            }
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHECKED_IN_MANIFEST: &str = include_str!("../../../adapters/MANIFEST.toml");

    #[test]
    fn checked_in_adapter_manifest_matches_disk_sha256_and_completeness() {
        let manifest = AdapterManifest::parse_toml(CHECKED_IN_MANIFEST).unwrap();
        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.milestone, "xsim-wave6.27e");
        assert_eq!(manifest.files.len(), 116);

        let adapters_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters");
        assert_eq!(manifest.verify_directory(&adapters_root), Ok(()));
    }

    #[test]
    fn rejects_path_traversal_bad_digest_and_wrong_group_prefix() {
        let bad_path = CHECKED_IN_MANIFEST.replace("kernel/afunix.c", "kernel/../escape.c");
        assert!(matches!(
            AdapterManifest::parse_toml(&bad_path),
            Err(AdapterManifestError::UnsafeRelativePath { .. })
        ));

        let wrong_prefix = CHECKED_IN_MANIFEST.replace(
            "path = \"networking/xsim_mdns_bridge.c\"\ngroup = \"networking\"",
            "path = \"display/xsim_mdns_bridge.c\"\ngroup = \"networking\"",
        );
        assert!(matches!(
            AdapterManifest::parse_toml(&wrong_prefix),
            Err(AdapterManifestError::UnsafeRelativePath { .. })
        ));

        let bad_sha = CHECKED_IN_MANIFEST
            .lines()
            .next_back()
            .map(|last| CHECKED_IN_MANIFEST.replace(last, "sha256 = \"deadbeef\""))
            .unwrap();
        // Replace first sha256 line reliably instead of blank last line.
        let line = CHECKED_IN_MANIFEST
            .lines()
            .find(|l| l.starts_with("sha256 = "))
            .unwrap();
        let mutated = CHECKED_IN_MANIFEST.replacen(line, "sha256 = \"bad\"", 1);
        let _ = bad_sha;
        assert!(matches!(
            AdapterManifest::parse_toml(&mutated),
            Err(AdapterManifestError::InvalidSha256 { .. })
        ));
    }
}
