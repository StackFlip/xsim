//! Persistent host configuration (`XSIM_CONFIG_DIR` / `$XDG_CONFIG_HOME/xsim/config.toml`).

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process;

use serde::{Deserialize, Serialize};

use crate::env::PathError;

/// Environment variable overriding the `xsim` config directory.
pub const ENV_CONFIG_DIR: &str = "XSIM_CONFIG_DIR";
/// Filename storing persisted `xsim` preferences.
pub const CONFIG_FILENAME: &str = "config.toml";

/// Persisted `xsim` user configuration (`config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XsimConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub container_engine: Option<String>,
}

impl Default for XsimConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            container_engine: None,
        }
    }
}

/// Errors encountered while reading or writing `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Io {
        op: &'static str,
        path: PathBuf,
        message: String,
    },
    Toml(String),
    UnsupportedSchema(u32),
    InvalidEngine(String),
    SymlinkRefused(PathBuf),
    MissingParent(PathBuf),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { op, path, message } => {
                write!(f, "{op} `{}` failed: {message}", path.display())
            }
            Self::Toml(msg) => write!(f, "invalid config.toml syntax: {msg}"),
            Self::UnsupportedSchema(ver) => write!(f, "unsupported config.toml schema {ver}"),
            Self::InvalidEngine(eng) => {
                write!(
                    f,
                    "invalid container_engine {eng:?}: expected \"podman\" or \"docker\""
                )
            }
            Self::SymlinkRefused(path) => {
                write!(f, "refusing symlink config path `{}`", path.display())
            }
            Self::MissingParent(path) => {
                write!(
                    f,
                    "config path `{}` has no parent directory",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// Resolve `<config_dir>/config.toml` from `XSIM_CONFIG_DIR`, `XDG_CONFIG_HOME`, or `HOME`.
///
/// # Errors
/// Returns [`PathError`] when overrides are empty/relative or no XDG/HOME base exists.
pub fn resolve_config_path(vars: &BTreeMap<String, String>) -> Result<PathBuf, PathError> {
    if let Some(raw) = vars.get(ENV_CONFIG_DIR) {
        if raw.is_empty() {
            return Err(PathError::EmptyOverride {
                var_name: ENV_CONFIG_DIR,
            });
        }
        let path = Path::new(raw);
        if !path.is_absolute() {
            return Err(PathError::RelativeOverride {
                var_name: ENV_CONFIG_DIR,
                value: raw.clone(),
            });
        }
        return Ok(path.join(CONFIG_FILENAME));
    }
    if let Some(xdg) = non_empty_abs(vars.get("XDG_CONFIG_HOME")) {
        return Ok(xdg.join("xsim").join(CONFIG_FILENAME));
    }
    let Some(home) = non_empty_abs(vars.get("HOME")) else {
        return Err(PathError::MissingBaseDir {
            fallback_kind: "XDG_CONFIG_HOME",
        });
    };
    Ok(home.join(".config").join("xsim").join(CONFIG_FILENAME))
}

fn non_empty_abs(raw: Option<&String>) -> Option<PathBuf> {
    let text = raw?;
    if text.is_empty() {
        return None;
    }
    let path = Path::new(text);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        None
    }
}

fn ensure_not_symlink(path: &Path) -> Result<bool, ConfigError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(ConfigError::SymlinkRefused(path.to_path_buf()));
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ConfigError::Io {
            op: "symlink_metadata",
            path: path.to_path_buf(),
            message: err.to_string(),
        }),
    }
}

impl XsimConfig {
    /// Load `config.toml` from `path`, returning `Self::default()` if the file does not exist.
    ///
    /// # Errors
    /// Returns [`ConfigError`] if `path` is a symlink, unreadable, malformed TOML, or invalid.
    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        if !ensure_not_symlink(path)? {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path).map_err(|err| ConfigError::Io {
            op: "read",
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        let parsed: Self =
            toml::from_str(&raw).map_err(|err| ConfigError::Toml(err.to_string()))?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Atomically write `config.toml` at `path`, refusing symlinks on destination or temp file.
    ///
    /// # Errors
    /// Returns [`ConfigError`] if validation fails, a symlink is encountered, or writing fails.
    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        let _exists = ensure_not_symlink(path)?;
        let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Err(ConfigError::MissingParent(path.to_path_buf()));
        };
        let _parent_exists = ensure_not_symlink(parent)?;
        fs::create_dir_all(parent).map_err(|err| ConfigError::Io {
            op: "create_dir_all",
            path: parent.to_path_buf(),
            message: err.to_string(),
        })?;
        let _parent_after = ensure_not_symlink(parent)?;
        let body =
            toml::to_string_pretty(self).map_err(|err| ConfigError::Toml(err.to_string()))?;
        let tmp = parent.join(format!(".{CONFIG_FILENAME}.tmp.{}", process::id()));
        let _tmp_exists = ensure_not_symlink(&tmp)?;
        fs::write(&tmp, format!("{body}\n")).map_err(|err| ConfigError::Io {
            op: "write",
            path: tmp.clone(),
            message: err.to_string(),
        })?;
        fs::rename(&tmp, path).map_err(|err| ConfigError::Io {
            op: "rename",
            path: path.to_path_buf(),
            message: err.to_string(),
        })
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.schema_version != 1 {
            return Err(ConfigError::UnsupportedSchema(self.schema_version));
        }
        if let Some(engine) = &self.container_engine {
            let trimmed = engine.trim();
            if trimmed != "podman" && trimmed != "docker" {
                return Err(ConfigError::InvalidEngine(engine.clone()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs as unix_fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        PathBuf::from(format!("/tmp/xsim-config-{tag}-{nanos}"))
    }

    #[test]
    fn resolves_config_paths_in_precedence_order() {
        let override_map = BTreeMap::from([
            (ENV_CONFIG_DIR.to_owned(), "/etc/xsim-cfg".to_owned()),
            ("XDG_CONFIG_HOME".to_owned(), "/xdg/cfg".to_owned()),
            ("HOME".to_owned(), "/home/dev".to_owned()),
        ]);
        assert_eq!(
            resolve_config_path(&override_map).unwrap(),
            PathBuf::from("/etc/xsim-cfg/config.toml")
        );

        let xdg_map = BTreeMap::from([
            ("XDG_CONFIG_HOME".to_owned(), "/xdg/cfg".to_owned()),
            ("HOME".to_owned(), "/home/dev".to_owned()),
        ]);
        assert_eq!(
            resolve_config_path(&xdg_map).unwrap(),
            PathBuf::from("/xdg/cfg/xsim/config.toml")
        );

        let home_map = BTreeMap::from([("HOME".to_owned(), "/home/dev".to_owned())]);
        assert_eq!(
            resolve_config_path(&home_map).unwrap(),
            PathBuf::from("/home/dev/.config/xsim/config.toml")
        );
    }

    #[test]
    fn roundtrips_config_and_refuses_symlinks_or_bad_engines() {
        let root = test_root("rt");
        let cfg_path = root.join("nested/config.toml");
        assert_eq!(
            XsimConfig::load_from_path(&cfg_path).unwrap(),
            XsimConfig::default()
        );

        let cfg = XsimConfig {
            schema_version: 1,
            container_engine: Some("docker".to_owned()),
        };
        cfg.save_atomic(&cfg_path).unwrap();
        assert_eq!(XsimConfig::load_from_path(&cfg_path).unwrap(), cfg);

        let bad = XsimConfig {
            schema_version: 1,
            container_engine: Some("bwrap".to_owned()),
        };
        assert!(matches!(
            bad.save_atomic(&cfg_path),
            Err(ConfigError::InvalidEngine(_))
        ));

        let symlink_path = root.join("link.toml");
        unix_fs::symlink(&cfg_path, &symlink_path).unwrap();
        assert!(matches!(
            XsimConfig::load_from_path(&symlink_path),
            Err(ConfigError::SymlinkRefused(_))
        ));
        assert!(matches!(
            cfg.save_atomic(&symlink_path),
            Err(ConfigError::SymlinkRefused(_))
        ));
        assert!(fs::remove_dir_all(&root).is_ok());
    }
}
