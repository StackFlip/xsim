//! Environment seam contract (`XSIM_APPLE_STORE`, `XSIM_RUNTIMES_DIR`, `XSIM_STATE_DIR`).

use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::path::{Path, PathBuf};

/// Environment variable pointing to the shared content-addressed Apple Artifact Store.
pub const ENV_APPLE_STORE: &str = "XSIM_APPLE_STORE";
/// Environment variable pointing to extracted iOS runtime roots.
pub const ENV_RUNTIMES_DIR: &str = "XSIM_RUNTIMES_DIR";
/// Environment variable pointing to mutable simulator runtime state and prefixes.
pub const ENV_STATE_DIR: &str = "XSIM_STATE_DIR";

/// Resolved host directories matching the `xtoolbox` ADR-0001 three-seam contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XsimPaths {
    pub apple_store: PathBuf,
    pub runtimes_dir: PathBuf,
    pub state_dir: PathBuf,
}

/// Errors produced when resolving `xsim` environment directory paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    /// An override variable was set to an empty string.
    EmptyOverride { var_name: &'static str },
    /// An override path was not absolute.
    RelativeOverride {
        var_name: &'static str,
        value: String,
    },
    /// Neither an override nor `XDG_*` / `HOME` was available for default path fallback.
    MissingBaseDir { fallback_kind: &'static str },
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyOverride { var_name } => {
                write!(f, "{var_name} is set to an empty path")
            }
            Self::RelativeOverride { var_name, value } => {
                write!(f, "{var_name} must be an absolute path, got {value:?}")
            }
            Self::MissingBaseDir { fallback_kind } => {
                write!(
                    f,
                    "cannot determine {fallback_kind}: missing XDG base and HOME"
                )
            }
        }
    }
}

impl std::error::Error for PathError {}

impl XsimPaths {
    /// Resolve `XsimPaths` from the current process environment.
    ///
    /// # Errors
    /// Returns [`PathError`] if an override is empty/relative or no XDG/HOME base exists.
    #[expect(
        clippy::disallowed_methods,
        reason = "explicit process-env boundary seam for XsimPaths"
    )]
    pub fn from_process_env() -> Result<Self, PathError> {
        let mut map = BTreeMap::new();
        for key in [
            ENV_APPLE_STORE,
            ENV_RUNTIMES_DIR,
            ENV_STATE_DIR,
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "HOME",
        ] {
            if let Some(val) = env::var_os(key)
                && let Some(text) = val.to_str()
            {
                map.insert(key.to_owned(), text.to_owned());
            }
        }
        Self::from_env_map(&map)
    }

    /// Resolve `XsimPaths` deterministically from an explicit environment key/value map.
    ///
    /// # Errors
    /// Returns [`PathError`] if an override is empty/relative or XDG/HOME fallbacks are absent.
    ///
    /// # Panics
    /// Panics only on an internal invariant violation if a resolved path is not absolute.
    pub fn from_env_map(vars: &BTreeMap<String, String>) -> Result<Self, PathError> {
        let apple_store = match parse_override(vars, ENV_APPLE_STORE)? {
            Some(path) => path,
            None => default_data_root(vars)?.join("apple"),
        };
        let runtimes_dir = match parse_override(vars, ENV_RUNTIMES_DIR)? {
            Some(path) => path,
            None => default_data_root(vars)?.join("runtimes"),
        };
        let state_dir = match parse_override(vars, ENV_STATE_DIR)? {
            Some(path) => path,
            None => default_state_root(vars)?,
        };
        assert!(apple_store.is_absolute());
        assert!(runtimes_dir.is_absolute());
        assert!(state_dir.is_absolute());
        Ok(Self {
            apple_store,
            runtimes_dir,
            state_dir,
        })
    }
}

fn parse_override(
    vars: &BTreeMap<String, String>,
    var_name: &'static str,
) -> Result<Option<PathBuf>, PathError> {
    let Some(raw) = vars.get(var_name) else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Err(PathError::EmptyOverride { var_name });
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(PathError::RelativeOverride {
            var_name,
            value: raw.clone(),
        });
    }
    Ok(Some(path.to_path_buf()))
}

fn default_data_root(vars: &BTreeMap<String, String>) -> Result<PathBuf, PathError> {
    if let Some(xdg) = non_empty_abs(vars.get("XDG_DATA_HOME")) {
        return Ok(xdg.join("xsim"));
    }
    let Some(home) = non_empty_abs(vars.get("HOME")) else {
        return Err(PathError::MissingBaseDir {
            fallback_kind: "XDG_DATA_HOME",
        });
    };
    Ok(home.join(".local/share/xsim"))
}

fn default_state_root(vars: &BTreeMap<String, String>) -> Result<PathBuf, PathError> {
    if let Some(xdg) = non_empty_abs(vars.get("XDG_STATE_HOME")) {
        return Ok(xdg.join("xsim"));
    }
    let Some(home) = non_empty_abs(vars.get("HOME")) else {
        return Err(PathError::MissingBaseDir {
            fallback_kind: "XDG_STATE_HOME",
        });
    };
    Ok(home.join(".local/state/xsim"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_xdg_and_home_fallbacks() {
        let mut vars = BTreeMap::new();
        vars.insert("HOME".to_owned(), "/home/dev".to_owned());
        let paths = XsimPaths::from_env_map(&vars).unwrap();
        assert_eq!(
            paths.apple_store,
            PathBuf::from("/home/dev/.local/share/xsim/apple")
        );
        assert_eq!(
            paths.runtimes_dir,
            PathBuf::from("/home/dev/.local/share/xsim/runtimes")
        );
        assert_eq!(
            paths.state_dir,
            PathBuf::from("/home/dev/.local/state/xsim")
        );
    }

    #[test]
    fn explicit_overrides_win_over_xdg() {
        let mut vars = BTreeMap::new();
        vars.insert("HOME".to_owned(), "/home/dev".to_owned());
        vars.insert(ENV_APPLE_STORE.to_owned(), "/store/apple".to_owned());
        vars.insert(ENV_RUNTIMES_DIR.to_owned(), "/store/runtimes".to_owned());
        vars.insert(ENV_STATE_DIR.to_owned(), "/var/xsim-state".to_owned());
        let paths = XsimPaths::from_env_map(&vars).unwrap();
        assert_eq!(paths.apple_store, PathBuf::from("/store/apple"));
        assert_eq!(paths.runtimes_dir, PathBuf::from("/store/runtimes"));
        assert_eq!(paths.state_dir, PathBuf::from("/var/xsim-state"));
    }

    #[test]
    fn rejects_empty_and_relative_overrides_and_missing_home() {
        let mut empty = BTreeMap::new();
        empty.insert(ENV_STATE_DIR.to_owned(), String::new());
        empty.insert("HOME".to_owned(), "/home/dev".to_owned());
        assert_eq!(
            XsimPaths::from_env_map(&empty).unwrap_err(),
            PathError::EmptyOverride {
                var_name: ENV_STATE_DIR
            }
        );

        let mut relative = BTreeMap::new();
        relative.insert(ENV_APPLE_STORE.to_owned(), "relative/path".to_owned());
        relative.insert("HOME".to_owned(), "/home/dev".to_owned());
        assert!(matches!(
            XsimPaths::from_env_map(&relative),
            Err(PathError::RelativeOverride {
                var_name: ENV_APPLE_STORE,
                ..
            })
        ));

        let bare = BTreeMap::new();
        assert!(matches!(
            XsimPaths::from_env_map(&bare),
            Err(PathError::MissingBaseDir { .. })
        ));
    }
}
